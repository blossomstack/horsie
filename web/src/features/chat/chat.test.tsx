import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type {
  ApprovalRequest,
  Message,
  QuestionRequest,
  Session,
  SessionViewResponse,
} from "../../api";
import { Composer } from "./Composer";
import { ApprovalCard, AskUserCard } from "./InteractivePrompts";
import {
  addOptimisticUserMessage,
  applySseEvent,
  clearDraft,
  createInitialTranscriptState,
  extractPageCardFromTool,
  extractPageIdsFromText,
  getComposerAction,
  prependOlderMessages,
  readDraft,
  reconcileSessionView,
  rollbackOptimisticMessage,
  writeDraft,
} from "./state";

function makeSession(overrides: Partial<Session> = {}): Session {
  return {
    id: "sess-1",
    spaceId: "sp-1",
    title: "Test Session",
    createdAt: "2026-01-01T00:00:00Z",
    updatedAt: "2026-01-01T00:00:00Z",
    providerId: "native",
    modelId: "test-model",
    target: { type: "Native", value: { providerId: "native", modelId: "test-model" } },
    messageCount: 1,
    isRunning: false,
    ...overrides,
  };
}

function makeMessage(id: string, role: Message["role"], text: string, createdAt: string): Message {
  return {
    id,
    role,
    content: [{ type: "Text", value: { text } }],
    createdAt,
  };
}

function makeView(
  session: Session,
  messages: Message[],
  overrides: Partial<SessionViewResponse> = {},
): SessionViewResponse {
  return {
    session,
    messages,
    hasMoreMessages: false,
    usage: {
      sessionId: session.id,
      contextUsed: 1000,
      contextWindow: 100_000,
      totalInputTokens: 600,
      totalOutputTokens: 400,
      totalCacheReadTokens: 0,
      totalCacheWriteTokens: 0,
      turnsWithUsage: 1,
    },
    activeSubagents: [],
    pendingMessages: [],
    ...overrides,
  };
}

describe("Send <-> Stop unified state machine", () => {
  it("obeys the UX rule: text/attachments ALWAYS win over Stop", () => {
    expect(getComposerAction("", 0, false, false)).toBe("disabled");
    expect(getComposerAction("   \n ", 0, false, false)).toBe("disabled");
    expect(getComposerAction("", 0, true, false)).toBe("stop");
    expect(getComposerAction("   ", 0, true, false)).toBe("stop");

    // Text in composer ALWAYS wins -> send (even while running!)
    expect(getComposerAction("steer now", 0, true, false)).toBe("send");
    expect(getComposerAction("hello", 0, false, false)).toBe("send");

    // Attachments ALWAYS win -> send (even while running!)
    expect(getComposerAction("", 1, true, false)).toBe("send");
    expect(getComposerAction("", 2, false, false)).toBe("send");

    // In-flight duplicate-send guard
    expect(getComposerAction("hello", 0, false, true)).toBe("sending");
    expect(getComposerAction("", 0, true, true)).toBe("sending");
  });
});

describe("Local per-session draft persistence", () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it("persists, isolates, and clears drafts per session", () => {
    expect(readDraft("sess-a")).toBe("");
    writeDraft("sess-a", "Draft for A");
    writeDraft("sess-b", "Draft for B");

    expect(readDraft("sess-a")).toBe("Draft for A");
    expect(readDraft("sess-b")).toBe("Draft for B");

    clearDraft("sess-a");
    expect(readDraft("sess-a")).toBe("");
    expect(readDraft("sess-b")).toBe("Draft for B");

    // Writing empty string removes the key cleanly
    writeDraft("sess-b", "");
    expect(readDraft("sess-b")).toBe("");
  });
});

describe("Transcript load-vs-SSE reconciliation", () => {
  it("ignores stale load generations and never blanks an already-loaded session", () => {
    const sess = makeSession();
    const m1 = makeMessage("m1", "User", "Hello", "2026-01-01T00:00:01Z");
    const m2 = makeMessage("m2", "Assistant", "Hi there!", "2026-01-01T00:00:02Z");

    let state = createInitialTranscriptState("sess-1");
    state = reconcileSessionView(state, makeView(sess, [m1, m2]), 2);
    expect(state.messages).toHaveLength(2);

    // Out-of-order stale response (gen 1) arrives later with fewer messages -> ignored!
    const stale = reconcileSessionView(state, makeView(sess, [m1]), 1);
    expect(stale).toBe(state);
    expect(stale.messages).toHaveLength(2);
  });

  it("preserves live SSE streaming deltas and newer messages during a background refresh", () => {
    const sessRunning = makeSession({ isRunning: true });
    const m1 = makeMessage("m1", "User", "Explain Rust", "2026-01-01T00:00:01Z");

    let state = createInitialTranscriptState("sess-1");
    state = reconcileSessionView(state, makeView(sessRunning, [m1]), 1);

    // Live SSE deltas arrive
    state = applySseEvent(state, {
      type: "TurnStart",
      value: { sessionId: "sess-1" },
    });
    state = applySseEvent(state, {
      type: "ThinkingDelta",
      value: { sessionId: "sess-1", delta: "Planning response..." },
    });
    state = applySseEvent(state, {
      type: "TextDelta",
      value: { sessionId: "sess-1", delta: "Rust is a systems language" },
    });

    // Background refresh arrives while still running -> must NOT wipe streaming buffer!
    state = reconcileSessionView(state, makeView(sessRunning, [m1]), 2);
    expect(state.streaming?.thinking).toBe("Planning response...");
    expect(state.streaming?.text).toBe("Rust is a systems language");

    // Final assistant message lands via SSE -> clears streaming buffer & appends message
    const m2 = makeMessage(
      "m2",
      "Assistant",
      "Rust is a systems language focused on safety.",
      "2026-01-01T00:00:05Z",
    );
    state = applySseEvent(state, {
      type: "MessageAdded",
      value: { sessionId: "sess-1", message: m2 },
    });
    expect(state.messages).toHaveLength(2);
    expect(state.streaming).toBeNull();

    state = applySseEvent(state, {
      type: "TurnEnd",
      value: { sessionId: "sess-1", stopReason: { type: "EndTurn" } },
    });
    expect(state.isRunning).toBe(false);
  });

  it("handles optimistic user message commit and rollback cleanly", () => {
    const sess = makeSession();
    let state = reconcileSessionView(createInitialTranscriptState("sess-1"), makeView(sess, []), 1);

    const optMsg = makeMessage("msg_opt_1", "User", "Ship it", "2026-01-01T00:00:10Z");
    state = addOptimisticUserMessage(state, optMsg);
    expect(state.messages).toHaveLength(1);
    expect(state.optimisticMessageIds).toEqual(["msg_opt_1"]);

    // Matching MessageAdded deduplicates in-place and clears optimistic flag
    state = applySseEvent(state, {
      type: "MessageAdded",
      value: { sessionId: "sess-1", message: optMsg },
    });
    expect(state.messages).toHaveLength(1);
    expect(state.optimisticMessageIds).toEqual([]);

    // Rollback removes failed optimistic message
    const failedMsg = makeMessage("msg_opt_2", "User", "Will fail", "2026-01-01T00:00:12Z");
    state = addOptimisticUserMessage(state, failedMsg);
    expect(state.messages).toHaveLength(2);
    state = rollbackOptimisticMessage(state, "msg_opt_2", "Network offline");
    expect(state.messages).toHaveLength(1);
    expect(state.lastError).toBe("Network offline");
  });

  it("prepends older paginated messages without duplicates", () => {
    const sess = makeSession();
    const m2 = makeMessage("m2", "User", "Second", "2026-01-01T00:00:02Z");
    const m3 = makeMessage("m3", "Assistant", "Third", "2026-01-01T00:00:03Z");
    let state = reconcileSessionView(
      createInitialTranscriptState("sess-1"),
      makeView(sess, [m2, m3], { hasMoreMessages: true, oldestMessageId: "m2" }),
      1,
    );

    const m1 = makeMessage("m1", "User", "First", "2026-01-01T00:00:01Z");
    state = prependOlderMessages(
      state,
      makeView(sess, [m1, m2], { hasMoreMessages: false, oldestMessageId: "m1" }),
    );
    expect(state.messages.map((m) => m.id)).toEqual(["m1", "m2", "m3"]);
    expect(state.hasMoreMessages).toBe(false);
  });

  it("extracts interactive page cards from horsie_page tool results and text links", () => {
    expect(
      extractPageIdsFromText("Review the spec at horsie://page/pg_123 and ti://page/pg_456."),
    ).toEqual(["pg_123", "pg_456"]);

    const card = extractPageCardFromTool(
      {
        id: "tc_1",
        name: "mcp__ti__horsie_page",
        arguments: { action: "publish", title: "Release Plan", summary: "v2 rollout" },
      },
      {
        toolCallId: "tc_1",
        toolName: "mcp__ti__horsie_page",
        isError: false,
        content: [
          {
            type: "Text",
            value: { text: JSON.stringify({ page: { id: "pg_99", title: "Release Plan" } }) },
          },
        ],
      },
    );
    expect(card).toEqual({
      pageId: "pg_99",
      title: "Release Plan",
      summary: "v2 rollout",
      action: "publish",
    });
  });
});

describe("Interactive prompts error recovery", () => {
  it("AskUserCard preserves selected options & freeform input on submit failure", async () => {
    const request: QuestionRequest = {
      id: "q-1",
      sessionId: "sess-1",
      toolCallId: "tc-1",
      prompt: "Which deployment target?",
      options: [
        { id: "staging", label: "Staging", description: "Safe preview env" },
        { id: "prod", label: "Production" },
      ],
      allowMultiple: false,
      allowFreeform: true,
    };

    const onSubmit = vi.fn().mockRejectedValueOnce(new Error("Server unreachable"));
    render(<AskUserCard request={request} onSubmit={onSubmit} />);

    fireEvent.click(screen.getByRole("button", { name: /staging/i }));
    const textarea = screen.getByLabelText(/freeform answer/i) as HTMLTextAreaElement;
    fireEvent.change(textarea, { target: { value: "Deploy after 5pm" } });

    fireEvent.click(screen.getByRole("button", { name: /^submit$/i }));

    // Error banner appears AND typed input + selection remain intact!
    expect(await screen.findByRole("alert")).toHaveTextContent("Server unreachable");
    expect(textarea.value).toBe("Deploy after 5pm");
    expect(screen.getByRole("button", { name: /staging/i })).toHaveAttribute(
      "aria-pressed",
      "true",
    );

    // Retry succeeds
    onSubmit.mockResolvedValueOnce(undefined);
    fireEvent.click(screen.getByRole("button", { name: /^submit$/i }));
    await waitFor(() => {
      expect(onSubmit).toHaveBeenCalledTimes(2);
      expect(onSubmit).toHaveBeenLastCalledWith("q-1", {
        selectedOptions: ["staging"],
        freeformText: "Deploy after 5pm",
        declined: false,
      });
    });
  });

  it("ApprovalCard stays visible and shows inline error when decision fails", async () => {
    const request: ApprovalRequest = {
      id: "apr-1",
      sessionId: "sess-1",
      toolCallId: "tc-2",
      toolName: "bash",
      arguments: { command: "rm -rf /tmp/build-cache" },
      reason: "Destructive shell command",
      source: "Rule",
    };

    const onDecide = vi.fn().mockRejectedValueOnce(new Error("Network timeout"));
    render(<ApprovalCard request={request} onDecide={onDecide} />);

    expect(screen.getByText("rm -rf /tmp/build-cache")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /^allow$/i }));

    // Card remains visible with inline error
    expect(await screen.findByRole("alert")).toHaveTextContent("Network timeout");
    expect(screen.getByRole("button", { name: /^allow$/i })).toBeEnabled();

    // Retry with Allow for Session
    onDecide.mockResolvedValueOnce(undefined);
    fireEvent.click(screen.getByRole("button", { name: /allow for session/i }));
    await waitFor(() => {
      expect(onDecide).toHaveBeenLastCalledWith("apr-1", { type: "AllowForSession" });
    });
  });
});

describe("Composer unified Send <-> Stop UI", () => {
  it("switches from Stop to Send when user types while running, and supports queued cancel", () => {
    const onSend = vi.fn();
    const onStop = vi.fn();
    const onCancelPending = vi.fn();

    const pendingMsg = makeMessage("pm-1", "User", "Next task", "2026-01-01T00:00:00Z");

    const { rerender } = render(
      <Composer
        sessionId="sess-1"
        draft=""
        onDraftChange={() => {}}
        attachments={[]}
        onAddFiles={() => {}}
        onRemoveAttachment={() => {}}
        onOpenLightbox={() => {}}
        pendingMessages={[pendingMsg]}
        onCancelPendingMessage={onCancelPending}
        isRunning={true}
        isSending={false}
        sendError={null}
        onDismissError={() => {}}
        onSend={onSend}
        onStop={onStop}
      />,
    );

    // Empty + running -> Stop button
    const stopBtn = screen.getByRole("button", { name: /stop generation/i });
    expect(stopBtn).toHaveAttribute("data-composer-action", "stop");
    fireEvent.click(stopBtn);
    expect(onStop).toHaveBeenCalledTimes(1);

    // Cancel queued pending message chip
    fireEvent.click(screen.getByRole("button", { name: /cancel queued message/i }));
    expect(onCancelPending).toHaveBeenCalledWith("pm-1");

    // Non-empty draft + running -> Send button wins!
    rerender(
      <Composer
        sessionId="sess-1"
        draft="Focus on tests first"
        onDraftChange={() => {}}
        attachments={[]}
        onAddFiles={() => {}}
        onRemoveAttachment={() => {}}
        onOpenLightbox={() => {}}
        pendingMessages={[]}
        onCancelPendingMessage={onCancelPending}
        isRunning={true}
        isSending={false}
        sendError={null}
        onDismissError={() => {}}
        onSend={onSend}
        onStop={onStop}
      />,
    );

    const sendBtn = screen.getByRole("button", { name: /send steering message/i });
    expect(sendBtn).toHaveAttribute("data-composer-action", "send");
    fireEvent.click(sendBtn);
    expect(onSend).toHaveBeenCalledTimes(1);

    // Enter sends, Shift+Enter does not
    const textarea = screen.getByLabelText(/message composer/i);
    fireEvent.keyDown(textarea, { key: "Enter", shiftKey: true });
    expect(onSend).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(textarea, { key: "Enter", shiftKey: false });
    expect(onSend).toHaveBeenCalledTimes(2);
  });
});
