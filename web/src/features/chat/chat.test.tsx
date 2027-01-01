import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  ApiError,
  HorsieApiClient,
  HorsieEventStream,
  type ApprovalRequest,
  type Message,
  type QuestionRequest,
  type Session,
  type SessionViewResponse,
} from "../../api";
import { sanitizeHeaderFilename } from "../../api/chat";
import { AppStoreProvider, RouterProvider, useRouter } from "../../state";
import { ChatView } from "./ChatView";
import { Composer } from "./Composer";
import { ApprovalCard, AskUserCard } from "./InteractivePrompts";
import { MarkdownContent } from "./MarkdownContent";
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

    fireEvent.click(screen.getByRole("radio", { name: /staging/i }));
    fireEvent.click(screen.getByRole("button", { name: /other/i }));
    const input = screen.getByLabelText(/other answer/i) as HTMLInputElement;
    fireEvent.change(input, { target: { value: "Deploy after 5pm" } });

    fireEvent.click(screen.getByRole("button", { name: /submit/i }));

    // Error banner appears AND typed input + selection remain intact!
    expect(await screen.findByRole("alert")).toHaveTextContent("Server unreachable");
    expect(input.value).toBe("Deploy after 5pm");
    expect(screen.getByRole("radio", { name: /staging/i })).toHaveAttribute("aria-checked", "true");

    // Retry succeeds
    onSubmit.mockResolvedValueOnce(undefined);
    fireEvent.click(screen.getByRole("button", { name: /submit/i }));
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

    expect(screen.getByText("$ rm -rf /tmp/build-cache")).toBeInTheDocument();
    // One click approves (no separate Submit), like main.
    expect(screen.queryByRole("button", { name: /^submit$/i })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /allow once/i }));
    expect(onDecide).toHaveBeenCalledWith("apr-1", { type: "AllowOnce" });

    // Card remains visible with inline error
    expect(await screen.findByRole("alert")).toHaveTextContent("Network timeout");
    expect(screen.getByRole("button", { name: /allow once/i })).toBeEnabled();

    // Retry with Allow for Session: one click again
    onDecide.mockResolvedValueOnce(undefined);
    fireEvent.click(screen.getByRole("button", { name: /allow for session/i }));
    await waitFor(() => {
      expect(onDecide).toHaveBeenLastCalledWith("apr-1", { type: "AllowForSession" });
    });
  });

  it("ApprovalCard: key 1 allows at once; Deny asks for an optional reason before sending", async () => {
    const request: ApprovalRequest = {
      id: "apr-k",
      sessionId: "sess-1",
      toolCallId: "tc-k",
      toolName: "bash",
      arguments: { command: "ls" },
      reason: "",
      source: "Rule",
    };
    const onDecide = vi.fn().mockResolvedValue(undefined);
    render(<ApprovalCard request={request} onDecide={onDecide} />);
    fireEvent.keyDown(screen.getByTestId("question-form-approval-apr-k"), { key: "1" });
    await waitFor(() => expect(onDecide).toHaveBeenCalledWith("apr-k", { type: "AllowOnce" }));

    // Clicking Deny sends nothing yet; Confirm deny with an empty reason uses the default.
    onDecide.mockClear();
    fireEvent.click(screen.getByRole("button", { name: /deny/i }));
    expect(onDecide).not.toHaveBeenCalled();
    expect(screen.getByLabelText(/reason for denying/i)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /confirm deny/i }));
    await waitFor(() =>
      expect(onDecide).toHaveBeenCalledWith("apr-k", { type: "Deny", value: "Denied by user" }),
    );
  });

  it("AskUserCard: a lone single-select question without Other answers on click", async () => {
    const request: QuestionRequest = {
      id: "q-one",
      sessionId: "sess-1",
      toolCallId: "tc-1",
      prompt: "Ship now?",
      options: [
        { id: "yes", label: "Yes" },
        { id: "no", label: "No" },
      ],
      allowMultiple: false,
      allowFreeform: false,
    };
    const onSubmit = vi.fn().mockResolvedValue(undefined);
    render(<AskUserCard request={request} onSubmit={onSubmit} />);
    expect(screen.queryByRole("button", { name: /^submit$/i })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /^no/i }));
    await waitFor(() =>
      expect(onSubmit).toHaveBeenCalledWith("q-one", {
        selectedOptions: ["no"],
        freeformText: undefined,
        declined: false,
      }),
    );
  });

  it("ApprovalCard: keyboard 3 opens Deny, the reason is sent, Enter confirms", async () => {
    const request: ApprovalRequest = {
      id: "apr-2",
      sessionId: "sess-1",
      toolCallId: "tc-3",
      toolName: "bash",
      arguments: { command: "git push --force" },
      reason: "Force push",
      source: "Rule",
    };
    const onDecide = vi.fn().mockResolvedValue(undefined);
    render(<ApprovalCard request={request} onDecide={onDecide} />);

    const form = screen.getByTestId("question-form-approval-apr-2");
    fireEvent.keyDown(form, { key: "3" });
    expect(onDecide).not.toHaveBeenCalled();
    const reason = screen.getByLabelText(/reason for denying/i);
    fireEvent.change(reason, { target: { value: "use a PR" } });
    fireEvent.keyDown(reason, { key: "Enter" });
    await waitFor(() => {
      expect(onDecide).toHaveBeenCalledWith("apr-2", { type: "Deny", value: "use a PR" });
    });
  });

  it("ApprovalCard shows 'Already answered elsewhere' on a 409 and can be closed", async () => {
    const request: ApprovalRequest = {
      id: "apr-3",
      sessionId: "sess-1",
      toolCallId: "tc-4",
      toolName: "read_file",
      arguments: { path: "/etc/hosts" },
      reason: "",
      source: "User",
    };
    const onDecide = vi.fn().mockRejectedValue(new ApiError(409, "conflict", "gone"));
    const onClose = vi.fn();
    render(<ApprovalCard request={request} onDecide={onDecide} onClose={onClose} />);

    fireEvent.click(screen.getByRole("button", { name: /allow once/i }));
    expect(await screen.findByRole("alert")).toHaveTextContent("Already answered elsewhere");
    expect(screen.getByRole("button", { name: /allow once/i })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: /close/i }));
    expect(onClose).toHaveBeenCalledWith("apr-3");
  });
});

describe("One-step prompts: guards", () => {
  const approval: ApprovalRequest = {
    id: "apr-g",
    sessionId: "sess-1",
    toolCallId: "tc-g",
    toolName: "bash",
    arguments: { command: "ls" },
    reason: "",
    source: "Rule",
  };

  function deferred() {
    let resolve!: () => void;
    const promise = new Promise<void>((res) => {
      resolve = res;
    });
    return { promise, resolve };
  }

  it("with the deny box open, digits don't send Allow; only Confirm deny / Cancel act", async () => {
    const onDecide = vi.fn().mockResolvedValue(undefined);
    render(<ApprovalCard request={approval} onDecide={onDecide} />);
    const form = screen.getByTestId("question-form-approval-apr-g");
    fireEvent.click(screen.getByRole("button", { name: /deny/i }));
    // Focus moves off the reason field (the keys land on the form itself).
    for (const key of ["1", "2", "3"]) fireEvent.keyDown(form, { key });
    expect(onDecide).not.toHaveBeenCalled();
    expect(screen.getByLabelText(/reason for denying/i)).toBeInTheDocument();

    // Cancel closes the box; digits work again.
    fireEvent.click(screen.getByRole("button", { name: /cancel/i }));
    fireEvent.keyDown(form, { key: "2" });
    await waitFor(() => expect(onDecide).toHaveBeenCalledWith("apr-g", { type: "AllowForSession" }));
  });

  it("Enter that commits an IME composition in the reason field doesn't confirm the deny", async () => {
    const onDecide = vi.fn().mockResolvedValue(undefined);
    render(<ApprovalCard request={approval} onDecide={onDecide} />);
    fireEvent.click(screen.getByRole("button", { name: /deny/i }));
    const reason = screen.getByLabelText(/reason for denying/i);
    fireEvent.change(reason, { target: { value: "ステージング" } });
    fireEvent.keyDown(reason, { key: "Enter", isComposing: true });
    fireEvent.keyDown(reason, { key: "Enter", keyCode: 229 });
    expect(onDecide).not.toHaveBeenCalled();
    fireEvent.keyDown(reason, { key: "Enter" });
    await waitFor(() =>
      expect(onDecide).toHaveBeenCalledWith("apr-g", { type: "Deny", value: "ステージング" }),
    );
  });

  it("double clicks and repeated keys send one decision", async () => {
    const d = deferred();
    const onDecide = vi.fn().mockReturnValue(d.promise);
    render(<ApprovalCard request={approval} onDecide={onDecide} />);
    const allow = screen.getByRole("button", { name: /allow once/i });
    fireEvent.click(allow);
    fireEvent.click(allow);
    fireEvent.keyDown(screen.getByTestId("question-form-approval-apr-g"), { key: "2" });
    fireEvent.click(screen.getByRole("button", { name: /allow for session/i }));
    expect(onDecide).toHaveBeenCalledTimes(1);
    expect(onDecide).toHaveBeenCalledWith("apr-g", { type: "AllowOnce" });
    await act(async () => {
      d.resolve();
      await d.promise;
    });
    expect(onDecide).toHaveBeenCalledTimes(1);
  });

  it("Decline is disabled while a one-click ask_user answer is in flight", async () => {
    const d = deferred();
    const onSubmit = vi.fn().mockReturnValue(d.promise);
    const request: QuestionRequest = {
      id: "q-g",
      sessionId: "sess-1",
      toolCallId: "tc",
      prompt: "Ship?",
      options: [
        { id: "yes", label: "Yes" },
        { id: "no", label: "No" },
      ],
      allowMultiple: false,
      allowFreeform: false,
    };
    render(<AskUserCard request={request} onSubmit={onSubmit} />);
    const decline = screen.getByRole("button", { name: /decline/i });
    expect(decline).toBeEnabled();
    fireEvent.click(screen.getByRole("button", { name: /^yes/i }));
    expect(decline).toBeDisabled();
    fireEvent.click(decline);
    expect(onSubmit).toHaveBeenCalledTimes(1);
    await act(async () => {
      d.resolve();
      await d.promise;
    });
    expect(decline).toBeEnabled();
  });

  it("ask_user with Other (or several choices) keeps Submit: clicking an option sends nothing", () => {
    const onSubmit = vi.fn().mockResolvedValue(undefined);
    const request: QuestionRequest = {
      id: "q-o",
      sessionId: "sess-1",
      toolCallId: "tc",
      prompt: "Target?",
      options: [
        { id: "a", label: "Alpha" },
        { id: "b", label: "Beta" },
      ],
      allowMultiple: true,
      allowFreeform: true,
    };
    render(<AskUserCard request={request} onSubmit={onSubmit} />);
    fireEvent.click(screen.getByRole("checkbox", { name: /alpha/i }));
    expect(onSubmit).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: /^submit$/i })).toBeEnabled();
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

describe("MarkdownContent internal links & URL sanitization", () => {
  function RouteObserver() {
    const { route } = useRouter();
    return <div data-testid="current-route">{JSON.stringify(route)}</div>;
  }

  it("preserves horsie:// page & issue links for in-app navigation while stripping javascript: URLs", () => {
    window.history.replaceState(null, "", "/hq");

    render(
      <RouterProvider>
        <RouteObserver />
        <MarkdownContent
          spaceId="sp-1"
          text={[
            "Open [Design Page](horsie://page/abc)",
            "and [#HorsieDev/42](horsie://issue/HorsieDev/42)",
            "and [Unsafe](javascript:alert(1)).",
          ].join(" ")}
        />
      </RouterProvider>,
    );

    const pageLink = screen.getByRole("link", { name: /design page/i });
    expect(pageLink).toHaveAttribute("href", "horsie://page/abc");
    fireEvent.click(pageLink);
    expect(screen.getByTestId("current-route")).toHaveTextContent(
      JSON.stringify({ kind: "page", pageId: "abc", spaceId: "sp-1" }),
    );

    const issueLink = screen.getByRole("link", { name: /#HorsieDev\/42/i });
    expect(issueLink).toHaveAttribute("href", "horsie://issue/HorsieDev/42");
    fireEvent.click(issueLink);
    expect(screen.getByTestId("current-route")).toHaveTextContent(
      JSON.stringify({ kind: "issues", spaceId: "sp-1", issueId: "42" }),
    );

    const unsafeEl = screen.getByText("Unsafe").closest("a");
    expect(unsafeEl).not.toBeNull();
    expect(unsafeEl?.getAttribute("href") ?? "").toBe("");
  });
});

describe("Header filename sanitization & pagination hasMoreMessages", () => {
  it("sanitizes Unicode filenames to ASCII-safe header values", () => {
    const safe = sanitizeHeaderFilename("截圖 2026–04–16 — 日本語 🚀.png");
    expect(safe).toMatch(/^[\x20-\x7E]+$/);
    expect(safe.endsWith(".png")).toBe(true);
    expect(() => new Headers({ "X-Filename": safe })).not.toThrow();
    expect(sanitizeHeaderFilename("   ")).toBe("attachment");
  });

  it("only preserves prev.hasMoreMessages when leading older messages exist", () => {
    const sess = makeSession();
    const m1 = makeMessage("m1", "User", "First", "2026-01-01T00:00:01Z");
    const m2 = makeMessage("m2", "User", "Optimistic trailing", "2026-01-01T00:00:05Z");

    let state = reconcileSessionView(
      createInitialTranscriptState("sess-1"),
      makeView(sess, [m1], { hasMoreMessages: false }),
      1,
    );
    state = addOptimisticUserMessage(state, m2);
    expect(state.messages).toHaveLength(2);

    // Server snapshot has only m1 (length 1 < prev length 2), with hasMoreMessages: true.
    // Because there are NO leading older messages, view.hasMoreMessages (true) must win.
    state = reconcileSessionView(state, makeView(sess, [m1], { hasMoreMessages: true }), 2);
    expect(state.hasMoreMessages).toBe(true);
  });
});

describe("ChatView cross-session race isolation", () => {
  function deferred<T>() {
    let resolve!: (value: T) => void;
    let reject!: (reason?: unknown) => void;
    const promise = new Promise<T>((res, rej) => {
      resolve = res;
      reject = rej;
    });
    return { promise, resolve, reject };
  }

  function jsonResponse(data: unknown, status = 200) {
    return new Response(JSON.stringify(data), {
      status,
      headers: { "Content-Type": "application/json" },
    });
  }

  beforeEach(() => {
    window.localStorage.clear();
    if (typeof HTMLElement !== "undefined" && typeof HTMLElement.prototype.scrollTo !== "function") {
      HTMLElement.prototype.scrollTo = () => {};
    }
  });

  it("ignores a late Session A refresh after switching to Session B", async () => {
    const sessA = makeSession({ id: "sess-a", title: "Session A" });
    const sessB = makeSession({ id: "sess-b", title: "Session B" });
    const msgA = makeMessage("ma-1", "Assistant", "Secret message from Session A", "2026-01-01T00:00:01Z");
    const msgB = makeMessage("mb-1", "Assistant", "Hello from Session B", "2026-01-01T00:00:02Z");

    const viewADeferred = deferred<Response>();

    const mockFetch = vi.fn<typeof fetch>(async (input) => {
      const url = String(input);
      if (url.endsWith("/api/v1/auth/status")) return jsonResponse({ authRequired: false, authenticated: true });
      if (url.endsWith("/api/v1/spaces")) return jsonResponse({ spaces: [] });
      if (url.endsWith("/api/v1/bots")) return jsonResponse({ bots: [] });
      if (url.endsWith("/api/v1/sessions")) return jsonResponse({ sessions: [sessA, sessB] });
      if (url.includes("/api/v1/user-inbox")) return jsonResponse({ openCount: 0, items: [] });
      if (url.endsWith("/api/v1/external-agents/probe")) return jsonResponse({ runtimes: [] });
      if (url.includes("/api/v1/sessions/sess-a/view")) {
        // Deliberately ignore AbortSignal to verify activeSessionIdRef guard
        return viewADeferred.promise;
      }
      if (url.includes("/api/v1/sessions/sess-b/view")) {
        return jsonResponse(makeView(sessB, [msgB]));
      }
      return jsonResponse({ ok: true });
    });

    const client = new HorsieApiClient({ baseUrl: "", fetchImpl: mockFetch });
    const eventStream = new HorsieEventStream({ url: "/api/v1/events" });
    vi.spyOn(eventStream, "start").mockImplementation(() => {});
    vi.spyOn(eventStream, "stop").mockImplementation(() => {});

    const { rerender } = render(
      <RouterProvider>
        <AppStoreProvider client={client} stream={eventStream}>
          <ChatView mode="session" spaceId="sp-1" sessionId="sess-a" />
        </AppStoreProvider>
      </RouterProvider>,
    );

    // Wait for Session A view fetch to be in-flight
    await waitFor(() => {
      expect(mockFetch).toHaveBeenCalledWith(
        expect.stringContaining("/api/v1/sessions/sess-a/view"),
        expect.anything(),
      );
    });

    // Switch to Session B before Session A's view resolves
    rerender(
      <RouterProvider>
        <AppStoreProvider client={client} stream={eventStream}>
          <ChatView mode="session" spaceId="sp-1" sessionId="sess-b" />
        </AppStoreProvider>
      </RouterProvider>,
    );

    // Session B transcript loads
    expect(await screen.findByText("Hello from Session B")).toBeInTheDocument();

    // Now Session A's stale view resolves late
    await act(async () => {
      viewADeferred.resolve(jsonResponse(makeView(sessA, [msgA])));
      await Promise.resolve();
    });

    // Session B's transcript MUST remain intact and NOT show Session A's message
    expect(screen.getByText("Hello from Session B")).toBeInTheDocument();
    expect(screen.queryByText("Secret message from Session A")).not.toBeInTheDocument();
  });

  it("isolates Session B composer & transcript when a Session A send settles after switching", async () => {
    const sessA = makeSession({ id: "sess-a", title: "Session A" });
    const sessB = makeSession({ id: "sess-b", title: "Session B" });
    const msgB = makeMessage("mb-1", "Assistant", "Session B content", "2026-01-01T00:00:02Z");

    writeDraft("sess-b", "Important Session B draft");

    const sendADeferred = deferred<Response>();

    const mockFetch = vi.fn<typeof fetch>(async (input, init) => {
      const url = String(input);
      if (url.endsWith("/api/v1/auth/status")) return jsonResponse({ authRequired: false, authenticated: true });
      if (url.endsWith("/api/v1/spaces")) return jsonResponse({ spaces: [] });
      if (url.endsWith("/api/v1/bots")) return jsonResponse({ bots: [] });
      if (url.endsWith("/api/v1/sessions")) return jsonResponse({ sessions: [sessA, sessB] });
      if (url.includes("/api/v1/user-inbox")) return jsonResponse({ openCount: 0, items: [] });
      if (url.endsWith("/api/v1/external-agents/probe")) return jsonResponse({ runtimes: [] });
      if (url.includes("/api/v1/sessions/sess-a/view")) return jsonResponse(makeView(sessA, []));
      if (url.includes("/api/v1/sessions/sess-b/view")) return jsonResponse(makeView(sessB, [msgB]));
      if (url.includes("/api/v1/sessions/sess-a/messages") && init?.method === "POST") {
        return sendADeferred.promise;
      }
      return jsonResponse({ ok: true });
    });

    const client = new HorsieApiClient({ baseUrl: "", fetchImpl: mockFetch });
    const eventStream = new HorsieEventStream({ url: "/api/v1/events" });
    vi.spyOn(eventStream, "start").mockImplementation(() => {});
    vi.spyOn(eventStream, "stop").mockImplementation(() => {});

    const { rerender } = render(
      <RouterProvider>
        <AppStoreProvider client={client} stream={eventStream}>
          <ChatView mode="session" spaceId="sp-1" sessionId="sess-a" />
        </AppStoreProvider>
      </RouterProvider>,
    );

    const composer = await screen.findByLabelText(/message composer/i);
    fireEvent.change(composer, { target: { value: "Draft for Session A" } });
    expect(readDraft("sess-a")).toBe("Draft for Session A");

    // Start sending in Session A
    fireEvent.click(screen.getByRole("button", { name: /send message/i }));
    await waitFor(() => {
      expect(mockFetch).toHaveBeenCalledWith(
        expect.stringContaining("/api/v1/sessions/sess-a/messages"),
        expect.objectContaining({ method: "POST" }),
      );
    });

    // Switch to Session B while Session A send is still in flight
    rerender(
      <RouterProvider>
        <AppStoreProvider client={client} stream={eventStream}>
          <ChatView mode="session" spaceId="sp-1" sessionId="sess-b" />
        </AppStoreProvider>
      </RouterProvider>,
    );

    expect(await screen.findByText("Session B content")).toBeInTheDocument();
    expect((screen.getByLabelText(/message composer/i) as HTMLTextAreaElement).value).toBe(
      "Important Session B draft",
    );

    // Session A send succeeds late
    await act(async () => {
      sendADeferred.resolve(
        jsonResponse({ sessionId: "sess-a", messageId: "msg-a-1", queued: false }),
      );
      await Promise.resolve();
    });

    // Session A's own localStorage draft WAS cleared, while Session B's live draft is untouched!
    expect(readDraft("sess-a")).toBe("");
    expect((screen.getByLabelText(/message composer/i) as HTMLTextAreaElement).value).toBe(
      "Important Session B draft",
    );
    expect(readDraft("sess-b")).toBe("Important Session B draft");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("does not leak Session A send errors into Session B when switched mid-send", async () => {
    const sessA = makeSession({ id: "sess-a", title: "Session A" });
    const sessB = makeSession({ id: "sess-b", title: "Session B" });
    const msgB = makeMessage("mb-1", "Assistant", "Session B healthy", "2026-01-01T00:00:02Z");

    writeDraft("sess-b", "Session B draft");
    const sendADeferred = deferred<Response>();

    const mockFetch = vi.fn<typeof fetch>(async (input, init) => {
      const url = String(input);
      if (url.endsWith("/api/v1/auth/status")) return jsonResponse({ authRequired: false, authenticated: true });
      if (url.endsWith("/api/v1/spaces")) return jsonResponse({ spaces: [] });
      if (url.endsWith("/api/v1/bots")) return jsonResponse({ bots: [] });
      if (url.endsWith("/api/v1/sessions")) return jsonResponse({ sessions: [sessA, sessB] });
      if (url.includes("/api/v1/user-inbox")) return jsonResponse({ openCount: 0, items: [] });
      if (url.endsWith("/api/v1/external-agents/probe")) return jsonResponse({ runtimes: [] });
      if (url.includes("/api/v1/sessions/sess-a/view")) return jsonResponse(makeView(sessA, []));
      if (url.includes("/api/v1/sessions/sess-b/view")) return jsonResponse(makeView(sessB, [msgB]));
      if (url.includes("/api/v1/sessions/sess-a/messages") && init?.method === "POST") {
        return sendADeferred.promise;
      }
      return jsonResponse({ ok: true });
    });

    const client = new HorsieApiClient({ baseUrl: "", fetchImpl: mockFetch });
    const eventStream = new HorsieEventStream({ url: "/api/v1/events" });
    vi.spyOn(eventStream, "start").mockImplementation(() => {});
    vi.spyOn(eventStream, "stop").mockImplementation(() => {});

    const { rerender } = render(
      <RouterProvider>
        <AppStoreProvider client={client} stream={eventStream}>
          <ChatView mode="session" spaceId="sp-1" sessionId="sess-a" />
        </AppStoreProvider>
      </RouterProvider>,
    );

    const composer = await screen.findByLabelText(/message composer/i);
    fireEvent.change(composer, { target: { value: "Will fail in Session A" } });
    fireEvent.click(screen.getByRole("button", { name: /send message/i }));

    await waitFor(() => {
      expect(mockFetch).toHaveBeenCalledWith(
        expect.stringContaining("/api/v1/sessions/sess-a/messages"),
        expect.objectContaining({ method: "POST" }),
      );
    });

    // Switch to Session B
    rerender(
      <RouterProvider>
        <AppStoreProvider client={client} stream={eventStream}>
          <ChatView mode="session" spaceId="sp-1" sessionId="sess-b" />
        </AppStoreProvider>
      </RouterProvider>,
    );
    expect(await screen.findByText("Session B healthy")).toBeInTheDocument();

    // Session A send fails late
    await act(async () => {
      sendADeferred.reject(new Error("Backend 500 for Session A"));
      await Promise.resolve();
    });

    // No error banner in Session B, Session B draft intact, Session A draft preserved in localStorage
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect((screen.getByLabelText(/message composer/i) as HTMLTextAreaElement).value).toBe(
      "Session B draft",
    );
    expect(readDraft("sess-a")).toBe("Will fail in Session A");
  });
});

describe("ChatView inline approval", () => {
  function jsonResponse(data: unknown, status = 200) {
    return new Response(JSON.stringify(data), {
      status,
      headers: { "Content-Type": "application/json" },
    });
  }

  beforeEach(() => {
    window.localStorage.clear();
    if (typeof HTMLElement !== "undefined" && typeof HTMLElement.prototype.scrollTo !== "function") {
      HTMLElement.prototype.scrollTo = () => {};
    }
  });

  function renderWithApproval(delivered: boolean) {
    const sess = makeSession({ id: "sess-ap", title: "Approval session" });
    const approval: ApprovalRequest = {
      id: "apr-live",
      sessionId: "sess-ap",
      toolCallId: "tc-live",
      toolName: "bash",
      arguments: { command: "ls -la" },
      reason: "Ask mode",
      source: "Rule",
    };
    const decisions: unknown[] = [];
    const mockFetch = vi.fn<typeof fetch>(async (input, init) => {
      const url = String(input);
      if (url.endsWith("/api/v1/auth/status")) return jsonResponse({ authRequired: false, authenticated: true });
      if (url.endsWith("/api/v1/spaces")) return jsonResponse({ spaces: [] });
      if (url.endsWith("/api/v1/bots")) return jsonResponse({ bots: [] });
      if (url.endsWith("/api/v1/sessions")) return jsonResponse({ sessions: [sess] });
      if (url.includes("/api/v1/user-inbox")) return jsonResponse({ openCount: 0, items: [] });
      if (url.endsWith("/api/v1/external-agents/probe")) return jsonResponse({ runtimes: [] });
      if (url.includes("/api/v1/sessions/sess-ap/view")) {
        return jsonResponse(makeView(sess, [], { pendingApproval: approval }));
      }
      if (url.includes("/api/v1/approvals/")) {
        decisions.push(JSON.parse(String(init?.body)));
        return jsonResponse({ delivered });
      }
      return jsonResponse({ ok: true });
    });
    const client = new HorsieApiClient({ baseUrl: "", fetchImpl: mockFetch });
    const eventStream = new HorsieEventStream({ url: "/api/v1/events" });
    vi.spyOn(eventStream, "start").mockImplementation(() => {});
    vi.spyOn(eventStream, "stop").mockImplementation(() => {});
    render(
      <RouterProvider>
        <AppStoreProvider client={client} stream={eventStream}>
          <ChatView mode="session" spaceId="sp-1" sessionId="sess-ap" />
        </AppStoreProvider>
      </RouterProvider>,
    );
    return { decisions };
  }

  it("typing digits and Enter in the composer never answers the approval", async () => {
    const { decisions } = renderWithApproval(true);
    await screen.findByRole("region", { name: /tool approval required/i });
    const composer = screen.getByRole("textbox", { name: "Message composer" });
    composer.focus();
    for (const key of ["1", "2", "3"]) {
      fireEvent.keyDown(composer, { key });
    }
    fireEvent.change(composer, { target: { value: "123" } });
    expect(screen.queryByLabelText(/reason for denying/i)).toBeNull();
    // Give any stray async submit a chance to run.
    await act(async () => {
      await Promise.resolve();
    });
    expect(decisions).toEqual([]);
    expect(screen.getByRole("button", { name: /allow once/i })).toBeEnabled();
  });

  it("one click allows, and `delivered: false` shows 'Already answered elsewhere' (409)", async () => {
    const { decisions } = renderWithApproval(false);
    const card = await screen.findByRole("region", { name: /tool approval required/i });
    fireEvent.click(within(card).getByRole("button", { name: /allow once/i }));
    await waitFor(() => expect(decisions).toEqual([{ decision: { type: "AllowOnce" } }]));
    expect(await within(card).findByRole("alert")).toHaveTextContent("Already answered elsewhere");
    fireEvent.click(within(card).getByRole("button", { name: /close/i }));
    await waitFor(() =>
      expect(screen.queryByRole("region", { name: /tool approval required/i })).toBeNull(),
    );
  });
});
