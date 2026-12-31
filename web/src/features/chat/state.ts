import type {
  AgentTarget,
  ApprovalRequest,
  ContentBlock,
  Message,
  QuestionRequest,
  ServerEvent,
  SessionViewResponse,
  ToolCall,
  ToolResult,
} from "../../api";
import type {
  SubagentFinishedPayload,
  SubagentStartedPayload,
} from "../../api/chat";
import type {
  ComposerAction,
  PageCardRef,
  StreamingTurn,
  SubagentEntry,
  TranscriptState,
} from "./types";

const DRAFT_STORAGE_PREFIX = "horsie_draft_v1:";

// ---- Initial & Reset State ----

export function createInitialTranscriptState(sessionId: string | null = null): TranscriptState {
  return {
    sessionId,
    session: null,
    messages: [],
    optimisticMessageIds: [],
    hasMoreMessages: false,
    oldestMessageId: undefined,
    usage: null,
    pendingQuestion: null,
    pendingApproval: null,
    pendingMessages: [],
    subagents: [],
    activeSubagents: [],
    streaming: null,
    isRunning: false,
    lastError: null,
    appliedLoadGeneration: 0,
    loadedOnce: false,
  };
}

// ---- Unified Send <-> Stop State Machine ----

/**
 * UX rule:
 * - Text (non-whitespace) or attached files ALWAYS wins -> "send" (even while running, to steer/queue).
 * - "stop" ONLY when composer is empty AND a turn is currently running.
 * - "sending" while a send request is in-flight (duplicate-send guard).
 * - "disabled" when empty and idle.
 */
export function getComposerAction(
  text: string,
  attachmentCount: number,
  isRunning: boolean,
  isSending: boolean,
): ComposerAction {
  if (isSending) return "sending";
  if (text.trim().length > 0 || attachmentCount > 0) return "send";
  if (isRunning) return "stop";
  return "disabled";
}

// ---- Draft Persistence (localStorage) ----

export function readDraft(sessionId: string): string {
  if (!sessionId) return "";
  try {
    return window.localStorage.getItem(`${DRAFT_STORAGE_PREFIX}${sessionId}`) ?? "";
  } catch {
    return "";
  }
}

export function writeDraft(sessionId: string, text: string): void {
  if (!sessionId) return;
  try {
    if (text.length === 0) {
      window.localStorage.removeItem(`${DRAFT_STORAGE_PREFIX}${sessionId}`);
    } else {
      window.localStorage.setItem(`${DRAFT_STORAGE_PREFIX}${sessionId}`, text);
    }
  } catch {
    // Ignore storage quota or privacy-mode errors
  }
}

export function clearDraft(sessionId: string): void {
  if (!sessionId) return;
  try {
    window.localStorage.removeItem(`${DRAFT_STORAGE_PREFIX}${sessionId}`);
  } catch {
    // Ignore storage errors
  }
}

// ---- Message Deduplication & Optimistic Updates ----

export function dedupeMessages(messages: Message[]): Message[] {
  const seen = new Map<string, number>();
  const out: Message[] = [];
  for (const msg of messages) {
    const existingIdx = seen.get(msg.id);
    if (existingIdx != null) {
      out[existingIdx] = msg;
    } else {
      seen.set(msg.id, out.length);
      out.push(msg);
    }
  }
  return out;
}

export function addOptimisticUserMessage(
  state: TranscriptState,
  message: Message,
): TranscriptState {
  return {
    ...state,
    messages: dedupeMessages([...state.messages, message]),
    optimisticMessageIds: state.optimisticMessageIds.includes(message.id)
      ? state.optimisticMessageIds
      : [...state.optimisticMessageIds, message.id],
    lastError: null,
  };
}

export function rollbackOptimisticMessage(
  state: TranscriptState,
  messageId: string,
  errorMessage?: string,
): TranscriptState {
  return {
    ...state,
    messages: state.messages.filter((m) => m.id !== messageId),
    optimisticMessageIds: state.optimisticMessageIds.filter((id) => id !== messageId),
    lastError: errorMessage ?? state.lastError,
  };
}

// ---- Subagent Extraction & Merging ----

export function isSubagentToolName(name: string): boolean {
  const lower = name.trim().toLowerCase();
  return (
    lower === "spawn_subagent" ||
    lower === "subagent" ||
    lower === "task" ||
    lower === "agent" ||
    lower.endsWith("__spawn_subagent") ||
    lower.endsWith("__subagent")
  );
}

function mergeSubagents(
  existing: SubagentEntry[],
  view: SessionViewResponse,
): SubagentEntry[] {
  const byToolCallId = new Map<string, SubagentEntry>();
  for (const entry of existing) {
    byToolCallId.set(entry.toolCallId, entry);
  }

  // Discover completed or historical subagent tool calls from loaded messages
  for (const msg of view.messages) {
    for (const block of msg.content) {
      if (block.type === "ToolCall" && isSubagentToolName(block.value.name)) {
        const tc = block.value;
        if (!byToolCallId.has(tc.id)) {
          const args = tc.arguments as Record<string, unknown> | null;
          const task =
            (typeof args?.task === "string" && args.task) ||
            (typeof args?.prompt === "string" && args.prompt) ||
            (typeof args?.description === "string" && args.description) ||
            tc.name;
          byToolCallId.set(tc.id, {
            subagentId: tc.id,
            toolCallId: tc.id,
            task,
            status: "finished",
          });
        }
      }
    }
  }

  // Overlay active subagents from view
  const activeIds = new Set<string>();
  for (const active of view.activeSubagents) {
    activeIds.add(active.toolCallId);
    const prev = byToolCallId.get(active.toolCallId);
    byToolCallId.set(active.toolCallId, {
      ...prev,
      subagentId: active.subagentId,
      toolCallId: active.toolCallId,
      sessionId: active.sessionId,
      task: active.task || prev?.task || "Subagent task",
      status: "running",
    });
  }

  // Mark any previously running subagent not in activeIds as finished if session isn't running
  if (!view.session.isRunning) {
    for (const [id, entry] of byToolCallId) {
      if (entry.status === "running" && !activeIds.has(id)) {
        byToolCallId.set(id, { ...entry, status: "finished" });
      }
    }
  }

  return Array.from(byToolCallId.values());
}

// ---- Load-vs-SSE Reconciliation ----

/**
 * Reconciles a `GET /api/v1/sessions/{id}/view` payload with current transcript state.
 * - Ignores stale responses (`loadGeneration < prev.appliedLoadGeneration`) when staying on the same session.
 * - Preserves live SSE messages & streaming deltas that arrived during an in-flight load.
 * - Never blanks out an already-loaded session on reconnect/refresh.
 */
export function reconcileSessionView(
  prev: TranscriptState,
  view: SessionViewResponse,
  loadGeneration: number,
): TranscriptState {
  const isSameSession = prev.sessionId === view.session.id;

  if (isSameSession && loadGeneration < prev.appliedLoadGeneration) {
    return prev;
  }

  let mergedMessages: Message[];
  let remainingOptimistic: string[];
  let preservedLeadingOlder = false;

  if (!isSameSession) {
    mergedMessages = dedupeMessages(view.messages);
    remainingOptimistic = [];
  } else {
    const viewIds = new Set(view.messages.map((m) => m.id));
    // Keep any optimistic messages or newer SSE messages that aren't in the server snapshot yet
    const optimisticSet = new Set(prev.optimisticMessageIds);
    const lastViewTime =
      view.messages.length > 0
        ? Date.parse(view.messages[view.messages.length - 1].createdAt)
        : 0;

    const trailingLive = prev.messages.filter((m) => {
      if (viewIds.has(m.id)) return false;
      if (optimisticSet.has(m.id)) return true;
      const msgTime = Date.parse(m.createdAt);
      return Number.isFinite(msgTime) && Number.isFinite(lastViewTime) && msgTime > lastViewTime;
    });

    // Preserve older messages already prepended via pagination
    const firstViewTime =
      view.messages.length > 0 ? Date.parse(view.messages[0].createdAt) : Number.POSITIVE_INFINITY;
    const leadingOlder = prev.messages.filter((m) => {
      if (viewIds.has(m.id)) return false;
      const msgTime = Date.parse(m.createdAt);
      return Number.isFinite(msgTime) && Number.isFinite(firstViewTime) && msgTime < firstViewTime;
    });

    preservedLeadingOlder = leadingOlder.length > 0;
    mergedMessages = dedupeMessages([...leadingOlder, ...view.messages, ...trailingLive]);
    remainingOptimistic = prev.optimisticMessageIds.filter((id) => !viewIds.has(id));
  }

  const isRunning = view.session.isRunning;

  // Preserve active streaming buffer if we're on the same session and a turn is running
  let streaming: StreamingTurn | null = null;
  if (isSameSession && isRunning && prev.streaming) {
    streaming = prev.streaming;
  }

  const subagents = mergeSubagents(isSameSession ? prev.subagents : [], view);

  return {
    sessionId: view.session.id,
    session: view.session,
    messages: mergedMessages,
    optimisticMessageIds: remainingOptimistic,
    hasMoreMessages: preservedLeadingOlder
      ? prev.hasMoreMessages
      : view.hasMoreMessages,
    oldestMessageId:
      mergedMessages.length > 0 ? mergedMessages[0].id : view.oldestMessageId,
    usage: view.usage,
    pendingQuestion: view.pendingQuestion ?? null,
    pendingApproval: view.pendingApproval ?? null,
    pendingMessages: view.pendingMessages ?? [],
    subagents,
    activeSubagents: view.activeSubagents ?? [],
    streaming,
    isRunning,
    lastError: isSameSession ? prev.lastError : null,
    appliedLoadGeneration: loadGeneration,
    loadedOnce: true,
  };
}

export function prependOlderMessages(
  prev: TranscriptState,
  olderView: SessionViewResponse,
): TranscriptState {
  if (prev.sessionId !== olderView.session.id) return prev;
  const merged = dedupeMessages([...olderView.messages, ...prev.messages]);
  return {
    ...prev,
    messages: merged,
    hasMoreMessages: olderView.hasMoreMessages,
    oldestMessageId: olderView.oldestMessageId ?? merged[0]?.id,
  };
}

// ---- Live SSE Event Application ----

function ensureStreaming(prev: TranscriptState): StreamingTurn {
  return (
    prev.streaming ?? {
      thinking: "",
      text: "",
      toolCalls: [],
      startedAt: Date.now(),
    }
  );
}

export function applySseEvent(
  prev: TranscriptState,
  event: ServerEvent,
): TranscriptState {
  if (!prev.sessionId) return prev;
  const targetSessionId = prev.sessionId;

  switch (event.type) {
    case "TurnStart": {
      const val = event.value as { sessionId: string };
      if (val.sessionId !== targetSessionId) return prev;
      return {
        ...prev,
        isRunning: true,
        lastError: null,
        streaming: prev.streaming ?? {
          thinking: "",
          text: "",
          toolCalls: [],
          startedAt: Date.now(),
        },
        session: prev.session ? { ...prev.session, isRunning: true } : prev.session,
      };
    }

    case "ThinkingDelta": {
      const val = event.value as { sessionId: string; delta: string };
      if (val.sessionId !== targetSessionId || !val.delta) return prev;
      const cur = ensureStreaming(prev);
      return {
        ...prev,
        isRunning: true,
        streaming: {
          ...cur,
          thinking: cur.thinking + val.delta,
        },
      };
    }

    case "TextDelta": {
      const val = event.value as { sessionId: string; delta: string };
      if (val.sessionId !== targetSessionId || !val.delta) return prev;
      const cur = ensureStreaming(prev);
      return {
        ...prev,
        isRunning: true,
        streaming: {
          ...cur,
          text: cur.text + val.delta,
        },
      };
    }

    case "ToolCallStarted": {
      const val = event.value as { sessionId: string; call: ToolCall };
      if (val.sessionId !== targetSessionId) return prev;
      const cur = ensureStreaming(prev);
      const exists = cur.toolCalls.some((t) => t.call.id === val.call.id);
      const nextCalls = exists
        ? cur.toolCalls.map((t) => (t.call.id === val.call.id ? { ...t, call: val.call } : t))
        : [...cur.toolCalls, { call: val.call, startedAt: Date.now() }];
      return {
        ...prev,
        isRunning: true,
        streaming: { ...cur, toolCalls: nextCalls },
      };
    }

    case "ToolCallFinished": {
      const val = event.value as { sessionId: string; result: ToolResult };
      if (val.sessionId !== targetSessionId) return prev;
      const cur = ensureStreaming(prev);
      const found = cur.toolCalls.some((t) => t.call.id === val.result.toolCallId);
      const nextCalls = found
        ? cur.toolCalls.map((t) =>
            t.call.id === val.result.toolCallId
              ? { ...t, result: val.result, finishedAt: Date.now() }
              : t,
          )
        : cur.toolCalls;
      return {
        ...prev,
        streaming: { ...cur, toolCalls: nextCalls },
      };
    }

    case "MessageAdded": {
      const val = event.value as { sessionId: string; message: Message };
      if (val.sessionId !== targetSessionId) return prev;
      const msg = val.message;
      const nextMessages = dedupeMessages([...prev.messages, msg]);
      const nextOptimistic = prev.optimisticMessageIds.filter((id) => id !== msg.id);
      // Remove from pending messages if a queued user message was just promoted
      const nextPending = prev.pendingMessages.filter((pm) => pm.id !== msg.id);

      // When an assistant message lands, clear the streamed text/thinking buffer (tool calls still in progress stay until finished)
      let nextStreaming = prev.streaming;
      if (msg.role === "Assistant" && nextStreaming) {
        const committedToolIds = new Set(
          msg.content
            .filter((b): b is Extract<ContentBlock, { type: "ToolCall" }> => b.type === "ToolCall")
            .map((b) => b.value.id),
        );
        const remainingCalls = nextStreaming.toolCalls.filter(
          (tc) => !committedToolIds.has(tc.call.id) && !tc.result,
        );
        nextStreaming =
          remainingCalls.length > 0
            ? {
                thinking: "",
                text: "",
                toolCalls: remainingCalls,
                startedAt: nextStreaming.startedAt,
              }
            : null;
      }

      // Discover any new subagent tool calls in the message
      let nextSubagents = prev.subagents;
      for (const block of msg.content) {
        if (block.type === "ToolCall" && isSubagentToolName(block.value.name)) {
          if (!nextSubagents.some((s) => s.toolCallId === block.value.id)) {
            const args = block.value.arguments as Record<string, unknown> | null;
            const task =
              (typeof args?.task === "string" && args.task) ||
              (typeof args?.prompt === "string" && args.prompt) ||
              block.value.name;
            nextSubagents = [
              ...nextSubagents,
              {
                subagentId: block.value.id,
                toolCallId: block.value.id,
                task,
                status: "running",
              },
            ];
          }
        }
      }

      return {
        ...prev,
        messages: nextMessages,
        optimisticMessageIds: nextOptimistic,
        pendingMessages: nextPending,
        streaming: nextStreaming,
        subagents: nextSubagents,
      };
    }

    case "SubagentStarted": {
      const val = event.value as SubagentStartedPayload;
      if (val.sessionId !== targetSessionId) return prev;
      const existingIdx = prev.subagents.findIndex((s) => s.toolCallId === val.toolCallId);
      const entry: SubagentEntry = {
        subagentId: val.subagentId,
        toolCallId: val.toolCallId,
        task: val.task,
        status: "running",
      };
      const nextSubagents =
        existingIdx >= 0
          ? prev.subagents.map((s, i) => (i === existingIdx ? { ...s, ...entry } : s))
          : [...prev.subagents, entry];
      return {
        ...prev,
        subagents: nextSubagents,
      };
    }

    case "SubagentFinished": {
      const val = event.value as SubagentFinishedPayload;
      if (val.sessionId !== targetSessionId) return prev;
      const existingIdx = prev.subagents.findIndex((s) => s.toolCallId === val.toolCallId);
      const updated: SubagentEntry = {
        subagentId: val.subagentId,
        toolCallId: val.toolCallId,
        task: prev.subagents[existingIdx]?.task ?? val.title,
        title: val.title,
        summary: val.summary,
        steps: val.steps,
        status: "finished",
      };
      const nextSubagents =
        existingIdx >= 0
          ? prev.subagents.map((s, i) => (i === existingIdx ? { ...s, ...updated } : s))
          : [...prev.subagents, updated];
      return {
        ...prev,
        subagents: nextSubagents,
        activeSubagents: prev.activeSubagents.filter((a) => a.toolCallId !== val.toolCallId),
      };
    }

    case "QuestionAsked": {
      const val = event.value as { request: QuestionRequest };
      if (val.request.sessionId !== targetSessionId) return prev;
      return {
        ...prev,
        pendingQuestion: val.request,
      };
    }

    case "QuestionAnswered": {
      const val = event.value as { sessionId: string; answer: { questionId: string } };
      if (val.sessionId !== targetSessionId) return prev;
      if (prev.pendingQuestion && prev.pendingQuestion.id !== val.answer.questionId) {
        return prev;
      }
      return {
        ...prev,
        pendingQuestion: null,
      };
    }

    case "ApprovalRequested": {
      const val = event.value as { request: ApprovalRequest };
      if (val.request.sessionId !== targetSessionId) return prev;
      return {
        ...prev,
        pendingApproval: val.request,
      };
    }

    case "ApprovalResolved": {
      const val = event.value as { sessionId: string; approvalId: string };
      if (val.sessionId !== targetSessionId) return prev;
      if (prev.pendingApproval && prev.pendingApproval.id !== val.approvalId) {
        return prev;
      }
      return {
        ...prev,
        pendingApproval: null,
      };
    }

    case "Interrupted":
    case "TurnEnd": {
      const val = event.value as { sessionId: string };
      if (val.sessionId !== targetSessionId) return prev;
      return {
        ...prev,
        isRunning: false,
        streaming: null,
        session: prev.session ? { ...prev.session, isRunning: false } : prev.session,
      };
    }

    case "Error": {
      const val = event.value as { sessionId: string; message: string };
      if (val.sessionId !== targetSessionId) return prev;
      return {
        ...prev,
        isRunning: false,
        streaming: null,
        lastError: val.message,
        session: prev.session ? { ...prev.session, isRunning: false } : prev.session,
      };
    }

    case "SessionUpdated": {
      const val = event.value as { session: NonNullable<TranscriptState["session"]> };
      if (val.session.id !== targetSessionId) return prev;
      return {
        ...prev,
        session: val.session,
        isRunning: val.session.isRunning,
      };
    }

    default:
      return prev;
  }
}

// ---- Page Card Extraction (mirrors crates/app/src/pages.rs) ----

export function isPageToolName(name: string): boolean {
  const trimmed = name.trim();
  return (
    trimmed === "horsie_page" ||
    trimmed === "mcp__horsie__horsie_page" ||
    trimmed === "mcp_horsie_horsie_page" ||
    trimmed.endsWith("__horsie_page") ||
    trimmed === "ti_page" ||
    trimmed === "mcp__ti__ti_page" ||
    trimmed === "mcp_ti_ti_page" ||
    trimmed.endsWith("__ti_page")
  );
}

export function extractPageIdsFromText(text: string): string[] {
  const ids: string[] = [];
  const seen = new Set<string>();
  const regex = /(?:horsie|ti):\/\/page\/([^\s)\]>"'`,;?#]+)/g;
  let match: RegExpExecArray | null;
  while ((match = regex.exec(text)) !== null) {
    const id = match[1].replace(/\.+$/, "");
    if (id && !id.includes("/") && !seen.has(id)) {
      seen.add(id);
      ids.push(id);
    }
  }
  return ids;
}

export function extractPageCardFromTool(
  call: ToolCall,
  result?: ToolResult,
): PageCardRef | null {
  if (!isPageToolName(call.name)) return null;
  const args = (call.arguments ?? {}) as Record<string, unknown>;
  const action = typeof args.action === "string" ? args.action : undefined;
  if (action && action !== "publish" && action !== "update" && action !== "get") {
    return null;
  }

  let pageId = typeof args.page_id === "string" ? args.page_id : undefined;
  let title = typeof args.title === "string" ? args.title : undefined;
  let summary = typeof args.summary === "string" ? args.summary : undefined;

  if (result && !result.isError) {
    for (const block of result.content) {
      if (block.type === "Text") {
        try {
          const parsed = JSON.parse(block.value.text) as Record<string, unknown>;
          const pageObj = (parsed.page ?? parsed) as Record<string, unknown>;
          if (typeof pageObj.id === "string") pageId = pageObj.id;
          else if (typeof parsed.page_id === "string") pageId = parsed.page_id;
          else if (typeof parsed.pageId === "string") pageId = parsed.pageId;
          if (typeof pageObj.title === "string") title = pageObj.title;
          if (typeof pageObj.summary === "string") summary = pageObj.summary;
        } catch {
          const ids = extractPageIdsFromText(block.value.text);
          if (ids[0]) pageId = ids[0];
        }
      }
    }
  }

  if (!pageId) return null;
  return { pageId, title, summary, action };
}

// ---- Formatting Helpers ----

export function formatTimestamp(iso: string): string {
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return "";
  const now = new Date();
  const sameDay =
    date.getFullYear() === now.getFullYear() &&
    date.getMonth() === now.getMonth() &&
    date.getDate() === now.getDate();
  if (sameDay) {
    return date.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
  }
  return date.toLocaleDateString([], {
    month: "short",
    day: "numeric",
    hour: "numeric",
    minute: "2-digit",
  });
}

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

export function formatTokenCount(tokens: number): string {
  if (tokens < 1000) return String(tokens);
  if (tokens < 1_000_000) return `${(tokens / 1000).toFixed(1)}k`;
  return `${(tokens / 1_000_000).toFixed(2)}M`;
}

export function formatTargetLabel(target?: AgentTarget, fallbackModel?: string): string {
  if (!target) return fallbackModel || "Default";
  switch (target.type) {
    case "Native":
      return target.value.modelId || target.value.providerId;
    case "ClaudeCode":
      return target.value.model ? `Claude Code · ${target.value.model}` : "Claude Code";
    case "Pi":
      return target.value.model ? `Pi · ${target.value.model}` : "Pi";
    case "Agy":
      return target.value.model ? `Agy · ${target.value.model}` : "Agy";
  }
}

export function summarizeToolArgs(_toolName: string, args: unknown): string {
  if (args == null) return "";
  if (typeof args === "string") return args.slice(0, 120);
  if (typeof args !== "object") return String(args);
  const obj = args as Record<string, unknown>;

  const priorityKeys = [
    "command",
    "cmd",
    "path",
    "file_path",
    "filePath",
    "query",
    "q",
    "pattern",
    "url",
    "title",
    "issue_id",
    "page_id",
    "action",
    "task",
    "prompt",
    "name",
  ];
  for (const key of priorityKeys) {
    const val = obj[key];
    if (typeof val === "string" && val.trim().length > 0) {
      const singleLine = val.trim().replace(/\s+/g, " ");
      return singleLine.length > 100 ? `${singleLine.slice(0, 100)}…` : singleLine;
    }
  }

  const keys = Object.keys(obj);
  if (keys.length === 0) return "";
  const preview = JSON.stringify(obj);
  return preview.length > 90 ? `${preview.slice(0, 90)}…` : preview;
}

export function formatToolDisplayName(name: string): string {
  const cleaned = name.replace(/^mcp__[^_]+__/, "");
  return cleaned;
}

export function fileToBase64(file: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      const result = typeof reader.result === "string" ? reader.result : "";
      const commaIdx = result.indexOf(",");
      resolve(commaIdx >= 0 ? result.slice(commaIdx + 1) : result);
    };
    reader.onerror = () => reject(reader.error ?? new Error("Failed to read file"));
    reader.readAsDataURL(file);
  });
}

export function generateClientId(prefix = "msg"): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return `${prefix}_${crypto.randomUUID()}`;
  }
  return `${prefix}_${Date.now()}_${Math.random().toString(36).slice(2, 10)}`;
}
