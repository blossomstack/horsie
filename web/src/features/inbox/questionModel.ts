import { ApiError } from "../../api";
import type {
  QuestionRequest,
  UserInboxAnswer,
  UserInboxAnswerInput,
  UserInboxItem,
  UserInboxQuestion,
} from "../../api";

/**
 * How an inbox item (or an inline chat prompt) is rendered and answered.
 * - `fyi`: one "Got it" action (acknowledge).
 * - `question`: creator questions, answered through `/answer`.
 * - `legacy`: pre-v2 item, Done / Not now.
 * - `approval` / `askUser`: system questions backing a waiting turn.
 * - `preV2`: an older server without `itemType`; only Done / Dismiss via `/resolve`.
 */
export type PromptKind = "fyi" | "question" | "legacy" | "approval" | "askUser" | "preV2";

export const MAX_KEYBOARD_OPTIONS = 6;

export function promptKind(item: UserInboxItem): PromptKind {
  if (!item.itemType) return "preV2";
  if (item.itemType === "Fyi") return "fyi";
  if (item.legacy) return "legacy";
  const key = item.dedupKey ?? "";
  if (item.pendingApproval || key.startsWith("approval:")) return "approval";
  if (item.pendingQuestion || key.startsWith("question:")) return "askUser";
  return "question";
}

export function isSystemKind(kind: PromptKind): boolean {
  return kind === "approval" || kind === "askUser";
}

/** Approvals take a note only with Deny (the deny reason); `ask_user` takes none. */
export type NotePolicy = "optional" | "denyReason" | "none";

export function notePolicy(kind: PromptKind): NotePolicy {
  switch (kind) {
    case "approval":
      return "denyReason";
    case "askUser":
      return "none";
    default:
      return "optional";
  }
}

export interface QuestionDraft {
  optionIds: string[];
  otherText: string;
  /** "Other…" input expanded (always shown when a question has no options). */
  otherOpen: boolean;
  /**
   * The user changed this draft (picked, typed, toggled Other… or chose Change). An untouched
   * draft only holds the creator's defaults, so it must never replace an answer saved elsewhere.
   */
  touched: boolean;
}

export type Drafts = Record<string, QuestionDraft>;

/**
 * Identifies a question set. Covers everything the server compares when deciding whether a
 * re-post keeps saved answers (prompts, labels, descriptions, defaults, flags), so any
 * re-posted change remounts the form.
 */
export function questionsSignature(questions: UserInboxQuestion[]): string {
  return JSON.stringify(
    questions.map((q) => [
      q.id,
      q.prompt,
      q.multi,
      q.allowOther,
      q.defaultOptionIds ?? [],
      q.options.map((o) => [o.id, o.label, o.description ?? ""]),
    ]),
  );
}

/**
 * Drafts plus a fresh one for every question that has neither a draft nor a saved answer
 * (e.g. a question that appeared after the form was built), so it can always be answered.
 */
export function withMissingDrafts(
  questions: UserInboxQuestion[],
  answers: UserInboxAnswer[] | undefined,
  drafts: Drafts,
): Drafts {
  let next: Drafts | null = null;
  for (const q of questions) {
    if (q.id in drafts || savedAnswer(answers, q.id)) continue;
    next ??= { ...drafts };
    next[q.id] = freshDraft(q);
  }
  return next ?? drafts;
}

/**
 * The drafts the form shows and sends, given the latest `answers` (a live update may bring
 * answers saved on another device):
 * - an untouched draft (defaults only) of a question that now has a saved answer is dropped,
 *   so the question collapses to that answer instead of overwriting it;
 * - questions with neither a draft nor a saved answer get a fresh draft.
 * Drafts the user touched are kept (they re-answer on purpose).
 */
export function reconciledDrafts(
  questions: UserInboxQuestion[],
  answers: UserInboxAnswer[] | undefined,
  drafts: Drafts,
): Drafts {
  let kept: Drafts | null = null;
  for (const [id, d] of Object.entries(drafts)) {
    if (d.touched || !savedAnswer(answers, id)) continue;
    kept ??= { ...drafts };
    delete kept[id];
  }
  return withMissingDrafts(questions, answers, kept ?? drafts);
}

/**
 * One-step prompts, where choosing an option sends it right away (like main's buttons):
 * - `legacy`: Done / Not now;
 * - `approval`: Allow once / Allow for session (Deny first asks for an optional reason);
 * - `single`: `ask_user` with one single-select question, options and no "Other".
 * Everything else picks options and then uses Submit.
 */
export type InstantMode = "legacy" | "approval" | "single" | null;

export function instantMode(kind: PromptKind, questions: UserInboxQuestion[]): InstantMode {
  if (kind === "legacy") return "legacy";
  if (kind === "approval") return "approval";
  if (kind === "askUser" && questions.length === 1) {
    const q = questions[0];
    if (!q.multi && !q.allowOther && q.options.length > 0) return "single";
  }
  return null;
}

export const DENY_OPTION_ID = "deny";

/**
 * Enter on a focused option chip: the chip's selection is what gets sent. An unselected
 * chip is selected first. Single-select then submits if the form is complete; multi-select
 * only adds it (a second Enter submits), so Enter never sends a choice the user didn't see.
 */
export function enterOnChip(
  questions: UserInboxQuestion[],
  answers: UserInboxAnswer[] | undefined,
  drafts: Drafts,
  questionId: string,
  optionId: string,
): { drafts: Drafts; submit: boolean } {
  const q = questions.find((x) => x.id === questionId);
  const draft = drafts[questionId];
  if (!q || !draft) return { drafts, submit: false };
  const selected = draft.optionIds.includes(optionId);
  if (selected) return { drafts, submit: isComplete(questions, answers, drafts) };
  const next = { ...drafts, [questionId]: toggleOption(q, draft, optionId) };
  return { drafts: next, submit: !q.multi && isComplete(questions, answers, next) };
}

export function savedAnswer(
  answers: UserInboxAnswer[] | undefined,
  questionId: string,
): UserInboxAnswer | undefined {
  return answers?.find((a) => a.questionId === questionId);
}

/** Questions without a saved answer start as drafts, with their defaults pre-selected. */
export function initialDrafts(
  questions: UserInboxQuestion[],
  answers: UserInboxAnswer[] | undefined,
): Drafts {
  const drafts: Drafts = {};
  for (const q of questions) {
    if (savedAnswer(answers, q.id)) continue;
    drafts[q.id] = freshDraft(q);
  }
  return drafts;
}

export function freshDraft(q: UserInboxQuestion): QuestionDraft {
  const valid = new Set(q.options.map((o) => o.id));
  const defaults = (q.defaultOptionIds ?? []).filter((id) => valid.has(id));
  return {
    optionIds: q.multi ? defaults : defaults.slice(0, 1),
    otherText: "",
    otherOpen: q.allowOther && q.options.length === 0,
    touched: false,
  };
}

/** Re-open a saved answer for editing, starting from the saved choice (a deliberate re-answer). */
export function draftFromAnswer(q: UserInboxQuestion, answer: UserInboxAnswer): QuestionDraft {
  const valid = new Set(q.options.map((o) => o.id));
  const other = answer.otherText ?? "";
  return {
    optionIds: answer.optionIds.filter((id) => valid.has(id)),
    otherText: other,
    otherOpen: (q.allowOther && q.options.length === 0) || other.trim().length > 0,
    touched: true,
  };
}

export function toggleOption(
  q: UserInboxQuestion,
  draft: QuestionDraft,
  optionId: string,
): QuestionDraft {
  const has = draft.optionIds.includes(optionId);
  if (q.multi) {
    return {
      ...draft,
      optionIds: has
        ? draft.optionIds.filter((id) => id !== optionId)
        : [...draft.optionIds, optionId],
      touched: true,
    };
  }
  return { ...draft, optionIds: has ? [] : [optionId], touched: true };
}

/** The "Other…" chip; collapsing discards the text so it isn't sent. */
export function toggleOther(draft: QuestionDraft): QuestionDraft {
  return {
    ...draft,
    otherOpen: !draft.otherOpen,
    otherText: draft.otherOpen ? "" : draft.otherText,
    touched: true,
  };
}

/** Typing in "Other…". */
export function editOther(draft: QuestionDraft, text: string): QuestionDraft {
  return { ...draft, otherText: text, touched: true };
}

export function isDraftAnswered(draft: QuestionDraft | undefined): boolean {
  if (!draft) return false;
  return draft.optionIds.length > 0 || draft.otherText.trim().length > 0;
}

/** Every question is either saved (and not being edited) or has an answered draft. */
export function isComplete(
  questions: UserInboxQuestion[],
  answers: UserInboxAnswer[] | undefined,
  drafts: Drafts,
): boolean {
  if (questions.length === 0) return false;
  return questions.every((q) =>
    q.id in drafts ? isDraftAnswered(drafts[q.id]) : Boolean(savedAnswer(answers, q.id)),
  );
}

/**
 * Answer inputs for every answered draft, in question order. An untouched draft (defaults
 * only) is skipped when the question already has a saved answer, so it never overwrites an
 * answer given elsewhere; untouched defaults of unanswered questions are sent (accepted).
 */
export function answerInputs(
  questions: UserInboxQuestion[],
  answers: UserInboxAnswer[] | undefined,
  drafts: Drafts,
): UserInboxAnswerInput[] {
  const out: UserInboxAnswerInput[] = [];
  for (const q of questions) {
    const d = drafts[q.id];
    if (!d || !isDraftAnswered(d)) continue;
    if (!d.touched && savedAnswer(answers, q.id)) continue;
    const other = q.allowOther ? d.otherText.trim() : "";
    out.push({
      questionId: q.id,
      optionIds: d.optionIds,
      ...(other ? { otherText: other } : {}),
    });
  }
  return out;
}

/** "Save progress" makes sense for multi-question items with some (not all) answers. */
export function canSavePartial(
  questions: UserInboxQuestion[],
  answers: UserInboxAnswer[] | undefined,
  drafts: Drafts,
): boolean {
  if (questions.length < 2) return false;
  if (isComplete(questions, answers, drafts)) return false;
  return questions.some((q) => isDraftAnswered(drafts[q.id]));
}

/** Drops the drafts that were just saved, so those questions collapse. */
export function dropSavedDrafts(drafts: Drafts, saved: UserInboxAnswerInput[]): Drafts {
  const next = { ...drafts };
  for (const a of saved) delete next[a.questionId];
  return next;
}

/**
 * The question that keyboard digits act on: the focused one if it is open,
 * else the first open unanswered question, else the first open question.
 */
export function activeQuestionId(
  questions: UserInboxQuestion[],
  drafts: Drafts,
  focusedId?: string | null,
): string | null {
  if (focusedId && focusedId in drafts) return focusedId;
  const open = questions.filter((q) => q.id in drafts);
  const firstUnanswered = open.find((q) => !isDraftAnswered(drafts[q.id]));
  return (firstUnanswered ?? open[0])?.id ?? null;
}

/** Digit `n` (1-based) picks option `n` of the active question. */
export function pickByNumber(
  questions: UserInboxQuestion[],
  drafts: Drafts,
  focusedId: string | null | undefined,
  n: number,
): Drafts {
  const qid = activeQuestionId(questions, drafts, focusedId);
  if (!qid) return drafts;
  const q = questions.find((x) => x.id === qid);
  if (!q || n < 1 || n > Math.min(q.options.length, MAX_KEYBOARD_OPTIONS)) return drafts;
  return { ...drafts, [qid]: toggleOption(q, drafts[qid], q.options[n - 1].id) };
}

export function answerSummary(answer: UserInboxAnswer): string {
  const parts = [...answer.optionLabels];
  if (answer.otherText?.trim()) {
    parts.push(parts.length > 0 ? `Other: ${answer.otherText.trim()}` : answer.otherText.trim());
  }
  return parts.join(", ") || "Answered";
}

export function selectionHint(q: UserInboxQuestion): string {
  if (q.options.length === 0) return "Type an answer";
  return q.multi ? "Choose any" : "Choose one";
}

// ---- Inline chat prompts mapped onto the same question shape ----

export const APPROVAL_QUESTION_ID = "decision";
export const ASK_USER_QUESTION_ID = "answer";

export function approvalQuestion(prompt = "Allow this tool call?"): UserInboxQuestion {
  return {
    id: APPROVAL_QUESTION_ID,
    prompt,
    multi: false,
    allowOther: false,
    options: [
      { id: "allow_once", label: "Allow once" },
      { id: "allow_session", label: "Allow for session" },
      { id: "deny", label: "Deny" },
    ],
  };
}

export function askUserQuestion(req: QuestionRequest): UserInboxQuestion {
  return {
    id: ASK_USER_QUESTION_ID,
    prompt: req.prompt,
    multi: req.allowMultiple,
    allowOther: req.allowFreeform || req.options.length === 0,
    options: req.options.map((o) => ({ id: o.id, label: o.label, description: o.description })),
  };
}

export type ChatApprovalDecision =
  | { type: "AllowOnce" }
  | { type: "AllowForSession" }
  | { type: "Deny"; value: string };

export function approvalDecisionFromAnswer(
  answers: UserInboxAnswerInput[],
  note?: string,
): ChatApprovalDecision | null {
  const choice = answers.find((a) => a.questionId === APPROVAL_QUESTION_ID)?.optionIds[0];
  switch (choice) {
    case "allow_once":
      return { type: "AllowOnce" };
    case "allow_session":
      return { type: "AllowForSession" };
    case "deny":
      return { type: "Deny", value: note?.trim() || "Denied by user" };
    default:
      return null;
  }
}

// ---- Errors ----

export function isConflictError(err: unknown): boolean {
  return err instanceof ApiError && err.status === 409;
}

/** A network failure (fetch rejects with TypeError) or the browser reports offline. */
export function isOfflineError(err: unknown): boolean {
  if (typeof navigator !== "undefined" && navigator.onLine === false) return true;
  return err instanceof TypeError;
}

export const CONFLICT_MESSAGE = "Already answered elsewhere.";
export const OFFLINE_MESSAGE = "You're offline. Your answers are kept; try again when you reconnect.";

export function errorMessage(err: unknown, fallback: string): string {
  if (isConflictError(err)) return CONFLICT_MESSAGE;
  if (isOfflineError(err)) return OFFLINE_MESSAGE;
  return err instanceof Error && err.message ? err.message : fallback;
}
