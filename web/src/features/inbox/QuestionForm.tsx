import { useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import {
  AlertCircle,
  Check,
  CheckCircle2,
  Loader2,
  MessageSquarePlus,
  Pencil,
  Send,
  ShieldCheck,
  X,
} from "lucide-react";
import type { UserInboxAnswer, UserInboxAnswerInput, UserInboxQuestion } from "../../api";
import {
  DENY_OPTION_ID,
  MAX_KEYBOARD_OPTIONS,
  activeQuestionId,
  answerInputs,
  answerSummary,
  canSavePartial,
  draftFromAnswer,
  dropSavedDrafts,
  enterOnChip,
  initialDrafts,
  instantMode,
  isComplete,
  isDraftAnswered,
  notePolicy,
  pickByNumber,
  savedAnswer,
  selectionHint,
  toggleOption,
  withMissingDrafts,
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
  /**
   * Secondary actions rendered after the primary ones. A function gets `busy` (an answer
   * is in flight) so callers can disable their own buttons meanwhile.
   */
  extraActions?: ReactNode | ((state: { busy: boolean }) => ReactNode);
  submitLabel?: string;
}

const chipBase =
  "group inline-flex min-h-8 cursor-pointer items-start gap-2 rounded-lg border px-2.5 py-1.5 text-left text-[0.78125rem] transition-colors disabled:cursor-not-allowed disabled:opacity-55";
const chipIdle =
  "border-[var(--border-subtle)] bg-[var(--bg-surface)] text-[var(--text-primary)] hover:border-[var(--border-strong)] hover:bg-[var(--bg-hover)]";
const chipOn =
  "border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--text-primary)] ring-1 ring-[var(--accent)]";
const primaryBtn =
  "inline-flex cursor-pointer items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3 py-1.5 text-[0.75rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:cursor-not-allowed disabled:opacity-45";
const secondaryBtn =
  "inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-surface)] px-3 py-1.5 text-[0.75rem] font-medium text-[var(--text-primary)] transition-colors hover:bg-[var(--bg-hover)] disabled:cursor-not-allowed disabled:opacity-50";
const dangerBtn =
  "inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3 py-1.5 text-[0.75rem] font-medium text-[var(--status-danger-text)] transition-opacity hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50";
const kbdClass =
  "ml-0.5 hidden rounded border border-current/30 px-1 font-mono text-[0.625rem] leading-4 opacity-70 sm:inline";

/**
 * One rendering path for inbox questions, legacy Done / Not now, approvals and
 * `ask_user`, in the Inbox and inline in chat.
 *
 * One-step prompts (approvals, legacy, a lone single-select `ask_user`) send on click or
 * keypress; Deny first asks for an optional reason. Other items pick options, then Submit.
 * Keyboard: 1–6 choose an option of the focused (or first unanswered) question, Enter
 * submits. Enter on an option chip selects it before anything is sent.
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
  const [rawDrafts, setRawDrafts] = useState<Drafts>(() => initialDrafts(questions, answers));
  const [note, setNote] = useState("");
  const [noteOpen, setNoteOpen] = useState(false);
  const [denyOpen, setDenyOpen] = useState(false);
  const [denyReason, setDenyReason] = useState("");
  // "final" | "partial" | an instant option id while in flight.
  const [submitting, setSubmitting] = useState<string | null>(null);
  const [focusedQid, setFocusedQid] = useState<string | null>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  const inFlight = useRef(false);

  // Questions without a draft or saved answer (e.g. added by a re-post) get a fresh draft.
  const drafts = withMissingDrafts(questions, answers, rawDrafts);
  const instant = instantMode(kind, questions);
  const policy = notePolicy(kind);
  const locked = disabled || submitting !== null;
  const complete = isComplete(questions, answers, drafts);
  const partial = !instant && canSavePartial(questions, answers, drafts);
  const noteForSubmit = policy === "optional" && noteOpen && note.trim() ? note.trim() : undefined;

  const updateDraft = (qid: string, next: QuestionDraft) => {
    setRawDrafts((prev) => ({ ...withMissingDrafts(questions, answers, prev), [qid]: next }));
  };

  const send = async (
    key: string,
    inputs: UserInboxAnswerInput[],
    sendNote: string | undefined,
    final: boolean,
  ): Promise<boolean> => {
    // The ref also catches a second click/key in the same tick, before `locked` re-renders.
    if (locked || inFlight.current) return false;
    inFlight.current = true;
    setSubmitting(key);
    try {
      await onSubmit(inputs, sendNote, final);
      return true;
    } catch {
      // Keep drafts and notes for a retry; the caller renders the error.
      return false;
    } finally {
      inFlight.current = false;
      setSubmitting(null);
    }
  };

  const submitWith = async (from: Drafts, final: boolean) => {
    if (final ? !isComplete(questions, answers, from) : !canSavePartial(questions, answers, from)) {
      return;
    }
    const inputs = answerInputs(questions, from);
    const ok = await send(final ? "final" : "partial", inputs, noteForSubmit, final);
    if (ok && !final) {
      setRawDrafts((prev) => dropSavedDrafts(withMissingDrafts(questions, answers, prev), inputs));
    }
  };

  /** One-step prompts: send this option now (Deny opens the reason field instead). */
  const choose = (optionId: string) => {
    const q = questions[0];
    if (!q || locked) return;
    if (instant === "approval" && optionId === DENY_OPTION_ID) {
      setDenyOpen(true);
      return;
    }
    void send(optionId, [{ questionId: q.id, optionIds: [optionId] }], instant === "legacy" ? noteForSubmit : undefined, true);
  };

  const confirmDeny = () => {
    const q = questions[0];
    if (!q) return;
    void send(
      DENY_OPTION_ID,
      [{ questionId: q.id, optionIds: [DENY_OPTION_ID] }],
      denyReason.trim() || undefined,
      true,
    );
  };

  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.defaultPrevented || e.altKey) return;
    const target = e.target as HTMLElement;
    const tag = target.tagName;
    const inTextField = tag === "TEXTAREA" || tag === "INPUT";
    if (e.metaKey || e.ctrlKey) {
      // Cmd/Ctrl+Enter submits from a text field.
      if (e.key === "Enter") {
        e.preventDefault();
        if (instant === "approval" && denyOpen) confirmDeny();
        else if (!instant) void submitWith(drafts, true);
      }
      return;
    }
    if (e.key === "Enter") {
      // Enter that commits an IME composition (e.g. Japanese/Chinese input) isn't a submit.
      if (e.nativeEvent.isComposing || e.keyCode === 229) return;
      if (tag === "TEXTAREA") return;
      if (instant) {
        // Buttons activate natively (the focused option is what gets sent); Enter in the
        // deny reason confirms the deny.
        if (instant === "approval" && denyOpen && tag === "INPUT") {
          e.preventDefault();
          confirmDeny();
        }
        return;
      }
      if (tag === "BUTTON") {
        const { chipQuestion, chipOption } = target.dataset;
        if (chipQuestion && chipOption) {
          e.preventDefault();
          if (locked) return;
          const res = enterOnChip(questions, answers, drafts, chipQuestion, chipOption);
          setRawDrafts(res.drafts);
          if (res.submit) void submitWith(res.drafts, true);
          return;
        }
        // Other buttons keep their native Enter.
        if (!target.dataset.submitOnEnter) return;
      }
      e.preventDefault();
      void submitWith(drafts, true);
      return;
    }
    if (inTextField || locked) return;
    if (/^[1-9]$/.test(e.key)) {
      const n = Number(e.key);
      if (n > MAX_KEYBOARD_OPTIONS) return;
      if (instant) {
        // With the deny box open only Confirm deny / Cancel act; digits must not send Allow.
        if (instant === "approval" && denyOpen) return;
        const opt = questions[0]?.options[n - 1];
        if (opt) {
          e.preventDefault();
          choose(opt.id);
        }
        return;
      }
      e.preventDefault();
      setRawDrafts(pickByNumber(questions, drafts, focusedQid, n));
    }
  };

  // Safari doesn't focus buttons on click, so keys would never reach the form: take focus
  // on mouse-down when it is elsewhere (a clicked button or input still focuses itself).
  const onMouseDown = () => {
    const el = rootRef.current;
    if (el && !el.contains(document.activeElement)) el.focus();
  };

  const activeQid = activeQuestionId(questions, drafts, focusedQid);
  const singleQ = questions[0];

  return (
    <div
      ref={rootRef}
      data-testid={`question-form-${formId}`}
      // Focusable so digits/Enter work after clicking anywhere in the form.
      tabIndex={-1}
      onKeyDown={onKeyDown}
      onMouseDown={onMouseDown}
      className="mt-3 flex flex-col gap-3 outline-none"
    >
      {instant === "single" && singleQ && (
        <div role="group" aria-label={singleQ.prompt}>
          <div className="mb-1.5 text-[0.8125rem] font-medium text-[var(--text-primary)]">{singleQ.prompt}</div>
          <div className="flex flex-wrap gap-1.5">
            {singleQ.options.map((opt, oi) => (
              <button
                key={opt.id}
                type="button"
                disabled={locked}
                title={opt.description}
                onClick={() => choose(opt.id)}
                className={`${chipBase} ${chipIdle}`}
              >
                {submitting === opt.id && <Loader2 className="mt-0.5 h-3.5 w-3.5 animate-spin" />}
                <span className="min-w-0">
                  <span className="font-medium">{opt.label}</span>
                  {opt.description && (
                    <span className="block text-[0.71875rem] text-[var(--text-secondary)]">{opt.description}</span>
                  )}
                </span>
                {oi < MAX_KEYBOARD_OPTIONS && (
                  <kbd aria-hidden="true" className={`${kbdClass} mt-px`}>
                    {oi + 1}
                  </kbd>
                )}
              </button>
            ))}
          </div>
        </div>
      )}

      {!instant &&
        questions.map((q, qi) => {
          const saved = savedAnswer(answers, q.id);
          const draft = drafts[q.id];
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
                <span id={promptId} className="text-[0.8125rem] font-medium text-[var(--text-primary)]">
                  {questions.length > 1 && (
                    <span className="mr-1 text-[var(--text-muted)] tabular-nums">{qi + 1}.</span>
                  )}
                  {q.prompt}
                </span>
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
                    return (
                      <button
                        key={opt.id}
                        type="button"
                        role={q.multi ? "checkbox" : "radio"}
                        aria-checked={on}
                        data-chip-question={q.id}
                        data-chip-option={opt.id}
                        disabled={locked}
                        title={opt.description}
                        onClick={() => updateDraft(q.id, toggleOption(q, draft, opt.id))}
                        className={`${chipBase} ${on ? chipOn : chipIdle}`}
                      >
                        <span
                          aria-hidden="true"
                          className={`mt-px inline-flex h-4 w-4 shrink-0 items-center justify-center border text-white ${
                            q.multi ? "rounded" : "rounded-full"
                          } ${on ? "border-[var(--accent)] bg-[var(--accent)]" : "border-[var(--border-strong)]"}`}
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
                          <kbd aria-hidden="true" className={`${kbdClass} mt-px`}>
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
                    setRawDrafts((prev) => {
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

      {policy === "optional" && noteOpen && (
        <textarea
          rows={2}
          value={note}
          disabled={locked}
          autoFocus
          aria-label="Note"
          placeholder="Add a note (optional)…"
          onChange={(e) => setNote(e.target.value)}
          className="w-full resize-y rounded-lg border border-[var(--border-strong)] bg-[var(--bg-input)] px-2.5 py-2 text-[0.78125rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:border-[var(--accent)]"
        />
      )}

      {instant === "approval" && denyOpen && (
        <input
          type="text"
          value={denyReason}
          disabled={locked}
          autoFocus
          aria-label="Reason for denying"
          placeholder="Reason for denying (optional)…"
          onChange={(e) => setDenyReason(e.target.value)}
          className="w-full rounded-lg border border-[var(--status-danger-border)] bg-[var(--bg-input)] px-2.5 py-1.5 text-[0.78125rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:border-[var(--status-danger)]"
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
        {instant === "legacy" &&
          singleQ?.options.map((opt, oi) => (
            <button
              key={opt.id}
              type="button"
              disabled={locked}
              onClick={() => choose(opt.id)}
              className={oi === 0 ? primaryBtn : secondaryBtn}
            >
              {submitting === opt.id ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : oi === 0 ? (
                <Check className="h-3.5 w-3.5" />
              ) : null}
              {opt.label}
            </button>
          ))}

        {instant === "approval" &&
          singleQ &&
          (denyOpen ? (
            <>
              <button type="button" disabled={locked} onClick={confirmDeny} className={dangerBtn}>
                {submitting === DENY_OPTION_ID ? (
                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                ) : (
                  <X className="h-3.5 w-3.5" />
                )}
                Confirm deny
              </button>
              <button
                type="button"
                disabled={locked}
                onClick={() => setDenyOpen(false)}
                className={secondaryBtn}
              >
                Cancel
              </button>
            </>
          ) : (
            singleQ.options.map((opt, oi) => {
              const isDeny = opt.id === DENY_OPTION_ID;
              return (
                <button
                  key={opt.id}
                  type="button"
                  disabled={locked}
                  onClick={() => choose(opt.id)}
                  className={isDeny ? dangerBtn : oi === 0 ? primaryBtn : secondaryBtn}
                >
                  {submitting === opt.id ? (
                    <Loader2 className="h-3.5 w-3.5 animate-spin" />
                  ) : isDeny ? (
                    <X className="h-3.5 w-3.5" />
                  ) : oi === 0 ? (
                    <Check className="h-3.5 w-3.5" />
                  ) : (
                    <ShieldCheck className="h-3.5 w-3.5" />
                  )}
                  {isDeny ? "Deny…" : opt.label}
                  {oi < MAX_KEYBOARD_OPTIONS && (
                    <kbd aria-hidden="true" className={kbdClass}>
                      {oi + 1}
                    </kbd>
                  )}
                </button>
              );
            })
          ))}

        {!instant && (
          <button
            type="button"
            data-submit-on-enter="true"
            disabled={locked || !complete}
            onClick={() => void submitWith(drafts, true)}
            className={primaryBtn}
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
          <button type="button" disabled={locked} onClick={() => void submitWith(drafts, false)} className={secondaryBtn}>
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

        {typeof extraActions === "function" ? extraActions({ busy: submitting !== null }) : extraActions}

        {questions.length > 0 && (
          <span className="ml-auto hidden text-[0.6875rem] text-[var(--text-muted)] sm:inline">
            {instant
              ? instant === "approval" && denyOpen
                ? "Enter to confirm"
                : `1–${Math.min(singleQ?.options.length ?? 0, MAX_KEYBOARD_OPTIONS)} to choose`
              : openQuestionCount(questions, drafts) > 0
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
