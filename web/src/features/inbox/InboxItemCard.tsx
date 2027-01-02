import { useEffect, useState } from "react";
import { AlertCircle, Check, CheckCircle2, ExternalLink, Loader2, RotateCcw, X } from "lucide-react";
import type {
  Bot,
  HorsieApiClient,
  Space,
  UserInboxAnswerInput,
  UserInboxItem,
  UserInboxKind,
  UserInboxUrgency,
} from "../../api";
import {
  acknowledgeUserInboxItem,
  answerUserInboxItem,
  reopenUserInboxItem,
  resolveUserInboxItem,
  submitQuestionAnswer,
} from "../../api/inbox";
import { ApiError } from "../../api";
import { BotAvatar } from "../../components/BotAvatar";
import { MarkdownContent } from "../chat/MarkdownContent";
import { formatRelativeTimestamp } from "../comms/commsUtils";
import { ApprovalDetails, isApprovalTimedOut } from "./ApprovalDetails";
import {
  isTimedOutNote,
  kindLabel,
  linkButtonLabel,
  parseInboxDeepLink,
  statusLabel,
  urgencyLabel,
} from "./inboxUtils";
import { QuestionForm } from "./QuestionForm";
import {
  CONFLICT_MESSAGE,
  answerSummary,
  errorMessage,
  questionsSignature,
  isConflictError,
  isSystemKind,
  promptKind,
  savedAnswer,
  type PromptKind,
} from "./questionModel";

export interface InboxItemCardProps {
  item: UserInboxItem;
  api: HorsieApiClient;
  bot?: Bot;
  spaces: Space[];
  nowMs: number;
  offline: boolean;
  onItemUpdated: (item: UserInboxItem) => void;
  /** 409: the prompt was answered elsewhere. The view shows a notice and refreshes. */
  onConflict: (item: UserInboxItem) => void;
  onOpenLink: (item: UserInboxItem) => void;
}

function urgencyBadgeClass(urgency: UserInboxUrgency): string {
  switch (urgency) {
    case "Urgent":
      return "border-[var(--priority-urgent-border)] bg-[var(--priority-urgent-bg)] text-[var(--priority-urgent-text)] font-semibold";
    case "High":
      return "border-[var(--status-warning-border)] bg-[var(--status-warning-bg)] text-[var(--status-warning-text)] font-semibold";
    case "Normal":
      return "border-[var(--border-subtle)] bg-[var(--bg-rail-space)] text-[var(--text-secondary)] font-medium";
    case "Low":
      return "border-[var(--border-subtle)] bg-transparent text-[var(--text-muted)] font-medium";
  }
}

function kindBadgeClass(kind: UserInboxKind): string {
  switch (kind) {
    case "Approval":
      return "border-[var(--status-warning-border)] bg-[var(--status-warning-bg)]/60 text-[var(--status-warning-text)]";
    case "Credentials":
      return "border-[var(--status-danger-border)] bg-[var(--status-danger-bg)]/60 text-[var(--status-danger-text)]";
    case "Decision":
      return "border-[var(--accent)]/30 bg-[var(--accent-soft)] text-[var(--accent-text)]";
    case "Review":
    case "Action":
      return "border-[var(--border-subtle)] bg-[var(--bg-active)] text-[var(--text-secondary)]";
  }
}

function typeLabel(kind: PromptKind, item: UserInboxItem): string {
  switch (kind) {
    case "fyi":
      return "FYI";
    case "approval":
      return "Approval";
    case "askUser":
      return "Question";
    case "question":
      return (item.questions?.length ?? 0) > 1 ? `${item.questions?.length} questions` : "Question";
    default:
      return kindLabel(item.kind);
  }
}

function InboxItemAvatar({ item, bot }: { item: UserInboxItem; bot?: Bot }) {
  const [imgFailed, setImgFailed] = useState(false);
  const src = item.avatarUrl;

  useEffect(() => {
    setImgFailed(false);
  }, [src]);

  if (src && !imgFailed) {
    return (
      <img
        src={src}
        alt={item.spaceName ?? "Space"}
        width={28}
        height={28}
        onError={() => setImgFailed(true)}
        className="h-7 w-7 shrink-0 rounded-full object-cover ring-1 ring-[var(--border-subtle)]"
      />
    );
  }
  if (bot) {
    return <BotAvatar bot={bot} fallbackLabel={item.spaceName} size={28} />;
  }
  return (
    <span
      aria-hidden="true"
      className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-full bg-[var(--bg-active)] text-[0.875rem] ring-1 ring-[var(--border-subtle)] select-none"
    >
      {item.spaceIcon?.trim() || "🧭"}
    </span>
  );
}

const primaryBtn =
  "inline-flex cursor-pointer items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3 py-1.5 text-[0.75rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:cursor-not-allowed disabled:opacity-50";
const secondaryBtn =
  "inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-surface)] px-3 py-1.5 text-[0.75rem] font-medium text-[var(--text-primary)] transition-colors hover:bg-[var(--bg-hover)] disabled:cursor-not-allowed disabled:opacity-50";
const ghostBtn =
  "inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--border-subtle)] bg-transparent px-2.5 py-1.5 text-[0.75rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:cursor-not-allowed disabled:opacity-50";

/** One inbox item: FYI, question(s), legacy, approval or `ask_user`, open or resolved. */
export function InboxItemCard({
  item,
  api,
  bot,
  spaces,
  nowMs,
  offline,
  onItemUpdated,
  onConflict,
  onOpenLink,
}: InboxItemCardProps) {
  const [busy, setBusy] = useState<"ack" | "dismiss" | "reopen" | "done" | "decline" | null>(null);
  const [error, setError] = useState<string | null>(null);

  const kind = promptKind(item);
  const isOpen = item.status === "Open";
  const system = isSystemKind(kind);
  const questions = item.questions ?? [];
  const parsedLink = parseInboxDeepLink(item.link, spaces, item.spaceId);
  const timedOut = kind === "approval" && isApprovalTimedOut(item.expiresAt, nowMs);

  const handleError = (err: unknown, fallback: string) => {
    if (isConflictError(err)) {
      setError(errorMessage(err, fallback));
      onConflict(item);
    } else {
      setError(errorMessage(err, fallback));
    }
  };

  const run = async (
    which: "ack" | "dismiss" | "reopen" | "done",
    call: () => Promise<UserInboxItem>,
    fallback: string,
  ) => {
    if (busy) return;
    setBusy(which);
    setError(null);
    try {
      onItemUpdated(await call());
    } catch (err) {
      handleError(err, fallback);
    } finally {
      setBusy(null);
    }
  };

  const submitAnswers = async (
    answers: UserInboxAnswerInput[],
    note: string | undefined,
  ): Promise<void> => {
    setError(null);
    try {
      const updated = await answerUserInboxItem(item.id, { answers, note }, api);
      onItemUpdated(updated);
    } catch (err) {
      handleError(err, "Failed to save your answer.");
      throw err;
    }
  };

  // `formBusy`: an answer from the question form is in flight.
  const dismissButton = (formBusy = false) => (
    <button
      type="button"
      disabled={Boolean(busy) || offline || formBusy}
      onClick={() =>
        void run(
          "dismiss",
          () => resolveUserInboxItem(item.id, { status: "dismissed" }, api),
          "Failed to dismiss.",
        )
      }
      className={ghostBtn}
    >
      {busy === "dismiss" ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <X className="h-3.5 w-3.5" />}
      Dismiss
    </button>
  );

  const decline = async () => {
    const req = item.pendingQuestion;
    if (!req || busy) return;
    setBusy("decline");
    setError(null);
    try {
      const res = await submitQuestionAnswer(req.id, { selectedOptions: [], declined: true }, api);
      if (!res.delivered) {
        handleError(new ApiError(409, "conflict", CONFLICT_MESSAGE), "");
      } else {
        onItemUpdated({ ...item, status: "Dismissed" });
      }
    } catch (err) {
      handleError(err, "Failed to decline.");
    } finally {
      setBusy(null);
    }
  };

  const declineButton = (formBusy: boolean) => (
    <button
      type="button"
      disabled={Boolean(busy) || offline || formBusy}
      onClick={() => void decline()}
      className={ghostBtn}
    >
      {busy === "decline" ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <X className="h-3.5 w-3.5" />}
      Decline
    </button>
  );

  const linkButton =
    parsedLink && item.link ? (
      <button
        type="button"
        onClick={() => onOpenLink(item)}
        className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg px-2.5 py-1.5 text-[0.75rem] font-semibold text-[var(--accent-text)] transition-colors hover:bg-[var(--accent-soft)]"
      >
        <span>{linkButtonLabel(item.link)}</span>
        <ExternalLink className="h-3.5 w-3.5" />
      </button>
    ) : null;

  const accentBorderClass =
    isOpen && item.urgency === "Urgent"
      ? "border-l-[3px] border-l-[var(--priority-urgent)]"
      : isOpen && item.urgency === "High"
        ? "border-l-[3px] border-l-[var(--status-warning)]"
        : "";

  const answeredQuestions = questions.filter((q) => savedAnswer(item.answers, q.id));

  return (
    <article
      data-testid={`inbox-item-${item.id}`}
      aria-label={item.title}
      className={`rounded-2xl border border-[var(--border-subtle)] bg-[var(--bg-surface-elevated)] p-4 shadow-[var(--shadow-sm)] transition-colors hover:border-[var(--border-strong)] ${accentBorderClass}`}
    >
      <div className="flex items-start gap-3">
        <div className="mt-0.5 shrink-0">
          <InboxItemAvatar item={item} bot={bot} />
        </div>
        <div className="min-w-0 flex-1">
          <h2 className="m-0 text-[0.875rem] font-semibold leading-snug text-[var(--text-primary)]">
            {item.title}
          </h2>
          <div className="mt-1 flex flex-wrap items-center gap-1.5 text-[0.71875rem]">
            <span className="font-medium text-[var(--text-secondary)]">{item.spaceName || "Space"}</span>
            <span className="text-[var(--text-muted)]">·</span>
            <span className="text-[var(--text-muted)] tabular-nums">
              {formatRelativeTimestamp(item.createdAt, nowMs)}
            </span>
            {item.urgency !== "Normal" && (
              <span
                className={`inline-flex items-center rounded-full border px-2 py-0.5 text-[0.65625rem] leading-none ${urgencyBadgeClass(item.urgency)}`}
              >
                {urgencyLabel(item.urgency)}
              </span>
            )}
            <span
              className={`inline-flex items-center rounded-full border px-2 py-0.5 text-[0.65625rem] leading-none font-medium ${kindBadgeClass(item.kind)}`}
            >
              {typeLabel(kind, item)}
            </span>
            {!isOpen && (
              <span className="inline-flex items-center rounded-full bg-[var(--bg-active)] px-2 py-0.5 text-[0.65625rem] leading-none font-medium text-[var(--text-secondary)]">
                {statusLabel(item.status)}
              </span>
            )}
          </div>
        </div>
      </div>

      {item.summary.trim() && (
        <div className="mt-2.5 text-[0.8125rem] leading-relaxed text-[var(--text-secondary)] [&_p]:my-1">
          <MarkdownContent text={item.summary} spaceId={item.spaceId} />
        </div>
      )}

      {/* Resolved: answers collapsed to the choice, plus the note. */}
      {!isOpen && answeredQuestions.length > 0 && kind !== "legacy" && (
        <ul className="m-0 mt-2.5 flex list-none flex-col gap-1 p-0">
          {answeredQuestions.map((q) => (
            <li
              key={q.id}
              className="flex flex-wrap items-center gap-x-2 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-3 py-1.5 text-[0.75rem]"
            >
              <CheckCircle2 className="h-3.5 w-3.5 shrink-0 text-[var(--status-running)]" />
              <span className="text-[var(--text-secondary)]">{q.prompt}</span>
              <span className="font-medium text-[var(--text-primary)]">
                {answerSummary(savedAnswer(item.answers, q.id)!)}
              </span>
            </li>
          ))}
        </ul>
      )}

      {!isOpen && item.resolutionNote?.trim() && (
        <div
          className={`mt-2.5 rounded-lg border px-3 py-2 text-[0.75rem] ${
            isTimedOutNote(item.resolutionNote)
              ? "border-[var(--status-warning-border)] bg-[var(--status-warning-bg)]/60 text-[var(--status-warning-text)]"
              : "border-[var(--border-subtle)] bg-[var(--bg-rail-space)] text-[var(--text-secondary)]"
          }`}
        >
          <span className="font-semibold text-[var(--text-primary)]">Note: </span>
          <span className="whitespace-pre-wrap">{item.resolutionNote}</span>
        </div>
      )}

      {isOpen && kind === "approval" && item.pendingApproval && (
        <ApprovalDetails approval={item.pendingApproval} expiresAt={item.expiresAt} nowMs={nowMs} />
      )}

      {isOpen && (kind === "question" || kind === "legacy" || system) && questions.length > 0 ? (
        <QuestionForm
          key={questionsSignature(questions)}
          formId={item.id}
          kind={kind as "question" | "legacy" | "approval" | "askUser"}
          questions={questions}
          answers={item.answers}
          disabled={offline || timedOut}
          error={error}
          onSubmit={(answers, note) => submitAnswers(answers, note)}
          extraActions={({ busy: formBusy }) => (
            <>
              {/* ask_user: Decline answers the waiting turn; Dismiss alone would leave it blocked. */}
              {kind === "askUser" && item.pendingQuestion
                ? declineButton(formBusy)
                : kind !== "legacy" && dismissButton(formBusy)}
              {linkButton}
            </>
          )}
        />
      ) : (
        <>
          {error && (
            <div
              role="alert"
              className="mt-2.5 flex items-center gap-1.5 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-2.5 py-1.5 text-[0.75rem] text-[var(--status-danger-text)]"
            >
              <AlertCircle className="h-3.5 w-3.5 shrink-0" />
              <span>{error}</span>
            </div>
          )}
          <div className="mt-3 flex flex-wrap items-center gap-1.5">
            {isOpen && kind === "fyi" && (
              <button
                type="button"
                autoFocus={false}
                disabled={Boolean(busy) || offline}
                onClick={() =>
                  void run("ack", () => acknowledgeUserInboxItem(item.id, undefined, api), "Failed to acknowledge.")
                }
                className={primaryBtn}
              >
                {busy === "ack" ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Check className="h-3.5 w-3.5" />}
                Got it
              </button>
            )}
            {isOpen && kind !== "fyi" && (
              <>
                {/* Pre-v2 server, or an open system item whose questions are missing. */}
                {!system && (
                  <button
                    type="button"
                    disabled={Boolean(busy) || offline}
                    onClick={() =>
                      void run(
                        "done",
                        () => resolveUserInboxItem(item.id, { status: "done" }, api),
                        "Failed to update inbox item.",
                      )
                    }
                    className={primaryBtn}
                  >
                    {busy === "done" ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Check className="h-3.5 w-3.5" />}
                    Done
                  </button>
                )}
                {dismissButton()}
              </>
            )}
            {!isOpen && !system && (
              <button
                type="button"
                disabled={Boolean(busy) || offline}
                onClick={() => void run("reopen", () => reopenUserInboxItem(item.id, api), "Failed to reopen.")}
                className={secondaryBtn}
              >
                {busy === "reopen" ? (
                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                ) : (
                  <RotateCcw className="h-3.5 w-3.5" />
                )}
                Reopen
              </button>
            )}
            {linkButton && <span className="ml-auto">{linkButton}</span>}
          </div>
        </>
      )}
    </article>
  );
}
