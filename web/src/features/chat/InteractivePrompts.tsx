import { HelpCircle, X } from "lucide-react";
import { useState } from "react";
import type { ApprovalRequest, QuestionRequest, UserInboxAnswerInput } from "../../api";
import type { ApprovalDecision, SubmitQuestionAnswerRequest } from "../../api/chat";
import { ApprovalDetails } from "../inbox/ApprovalDetails";
import { QuestionForm } from "../inbox/QuestionForm";
import {
  ASK_USER_QUESTION_ID,
  approvalDecisionFromAnswer,
  approvalQuestion,
  askUserQuestion,
  errorMessage,
  isConflictError,
} from "../inbox/questionModel";

// Inline chat prompts use the same QuestionForm as the Inbox, so approvals and
// `ask_user` look and behave the same in both places (keys 1–6, Enter).

interface AskUserCardProps {
  request: QuestionRequest;
  onSubmit: (requestId: string, answer: SubmitQuestionAnswerRequest) => Promise<void>;
  /** Called after a 409 ("answered elsewhere") once the user closes the card. */
  onClose?: (requestId: string) => void;
}

function useSubmitState() {
  const [error, setError] = useState<string | null>(null);
  const [conflict, setConflict] = useState(false);
  const fail = (err: unknown, fallback: string) => {
    setConflict(isConflictError(err));
    setError(errorMessage(err, fallback));
  };
  return { error, setError, conflict, fail };
}

function CloseButton({ onClick }: { onClick: () => void }) {
  return (
    <button
      type="button"
      onClick={onClick}
      className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--border-subtle)] px-2.5 py-1.5 text-[0.75rem] font-medium text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
    >
      <X className="h-3.5 w-3.5" />
      Close
    </button>
  );
}

export function AskUserCard({ request, onSubmit, onClose }: AskUserCardProps) {
  const { error, setError, conflict, fail } = useSubmitState();
  const [declining, setDeclining] = useState(false);

  const submit = async (answers: UserInboxAnswerInput[]) => {
    const a = answers.find((x) => x.questionId === ASK_USER_QUESTION_ID);
    setError(null);
    try {
      await onSubmit(request.id, {
        selectedOptions: a?.optionIds ?? [],
        freeformText: a?.otherText || undefined,
        declined: false,
      });
    } catch (err) {
      fail(err, "Failed to submit answer. Please retry.");
      throw err;
    }
  };

  const decline = async () => {
    if (declining) return;
    setDeclining(true);
    setError(null);
    try {
      await onSubmit(request.id, { selectedOptions: [], declined: true });
    } catch (err) {
      fail(err, "Failed to decline. Please retry.");
    } finally {
      setDeclining(false);
    }
  };

  return (
    <div
      role="region"
      aria-label="Agent question"
      className="rounded-xl border border-[var(--accent)]/40 bg-[var(--bg-surface)] p-4 shadow-[var(--shadow-md)]"
    >
      <div className="flex items-center gap-2 text-[0.6875rem] font-semibold uppercase tracking-wider text-[var(--accent-text)]">
        <HelpCircle className="h-3.5 w-3.5" />
        Question from agent
      </div>
      <QuestionForm
        key={request.id}
        formId={`ask-${request.id}`}
        kind="askUser"
        questions={[askUserQuestion(request)]}
        disabled={conflict || declining}
        error={error}
        onSubmit={(answers) => submit(answers)}
        extraActions={({ busy }) =>
          conflict && onClose ? (
            <CloseButton onClick={() => onClose(request.id)} />
          ) : (
            <button
              type="button"
              // Also disabled while a (one-click) answer is in flight.
              disabled={declining || conflict || busy}
              onClick={() => void decline()}
              className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--border-subtle)] px-2.5 py-1.5 text-[0.75rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-50"
            >
              Decline
            </button>
          )
        }
      />
    </div>
  );
}

interface ApprovalCardProps {
  request: ApprovalRequest;
  onDecide: (requestId: string, decision: ApprovalDecision) => Promise<void>;
  onClose?: (requestId: string) => void;
}

export function ApprovalCard({ request, onDecide, onClose }: ApprovalCardProps) {
  const { error, setError, conflict, fail } = useSubmitState();

  const submit = async (answers: UserInboxAnswerInput[], note: string | undefined) => {
    const decision = approvalDecisionFromAnswer(answers, note);
    if (!decision) return;
    setError(null);
    try {
      await onDecide(request.id, decision);
    } catch (err) {
      fail(err, "Failed to submit approval decision. Please retry.");
      throw err;
    }
  };

  return (
    <div
      role="region"
      aria-label="Tool approval required"
      className="rounded-xl border border-[var(--status-warning-border)] bg-[var(--bg-surface)] p-4 shadow-[var(--shadow-md)]"
    >
      <div className="-mt-3">
        <ApprovalDetails approval={request} />
      </div>
      <QuestionForm
        key={request.id}
        formId={`approval-${request.id}`}
        kind="approval"
        questions={[approvalQuestion()]}
        disabled={conflict}
        error={error}
        onSubmit={(answers, note) => submit(answers, note)}
        extraActions={conflict && onClose ? <CloseButton onClick={() => onClose(request.id)} /> : null}
      />
    </div>
  );
}
