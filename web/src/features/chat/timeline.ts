// Timeline projection for the session transcript. Mirrors `crates/app/src/timeline.rs` (desktop)
// and `TimelineViews.swift` (iOS): automated event messages parse into structured cards,
// consecutive thoughts/tool calls collapse into one activity group per run, and page cards sit
// below the group or text that referenced them.

import type { ContentBlock, Message, ToolCall, ToolResult } from "../../api";
import {
  extractPageCardFromTool,
  extractPageIdsFromText,
  formatToolDisplayName,
  summarizeToolArgs,
} from "./state";
import type { PageCardRef, StreamingTurn } from "./types";

// ---- Event notifications ----

export type EventNotificationKind =
  | "ScheduledWakeup"
  | "BotInboxDigest"
  | "BotInboxUrgent"
  | "BotInboxOther";

export function isBotInboxKind(kind: EventNotificationKind): boolean {
  return kind !== "ScheduledWakeup";
}

export interface BotInboxSummaryItem {
  /** Uppercase severity label (e.g. `URGENT`, `WARNING`, `INFO`, `LOW`). */
  severity: string;
  /** Event type identifier (e.g. `session_finished`). */
  eventType: string;
  /** Concise human-readable context extracted from the item title. */
  keyParam: string | null;
}

export interface ParsedEventNotification {
  kind: EventNotificationKind;
  title: string;
  body: string;
  botInboxItems: BotInboxSummaryItem[];
}

export interface NotificationPreview {
  text: string;
  isTruncated: boolean;
  hiddenLines: number;
}

function charCount(s: string): number {
  return Array.from(s).length;
}

function takeChars(s: string, n: number): string {
  return Array.from(s).slice(0, n).join("");
}

/** Rust `str::lines`: splits on `\n`, strips a trailing `\r`, no empty trailing line. */
function rustLines(s: string): string[] {
  if (s === "") return [];
  const parts = s.split("\n").map((l) => (l.endsWith("\r") ? l.slice(0, -1) : l));
  if (s.endsWith("\n")) parts.pop();
  return parts;
}

function truncateLineToChars(line: string, maxChars: number): string {
  if (maxChars === 0) return "";
  if (charCount(line) <= maxChars) return line.trimEnd();
  const slice = takeChars(line, maxChars);
  // Prefer breaking on whitespace near the end so we don't chop a word in half.
  const minWordBreak = Math.floor((maxChars * 3) / 4);
  let lastWs = -1;
  for (let i = slice.length - 1; i >= 0; i--) {
    if (/\s/u.test(slice[i])) {
      lastWs = i;
      break;
    }
  }
  if (lastWs >= 0) {
    const prefix = slice.slice(0, lastWs);
    if (charCount(prefix) >= minWordBreak) return prefix.trimEnd();
  }
  return slice.trimEnd();
}

/**
 * Collapsed preview for a notification body. Short bodies come back intact with
 * `isTruncated = false` so the UI shows no toggle.
 */
export function buildNotificationPreview(
  body: string,
  maxChars: number,
  maxLines: number,
): NotificationPreview {
  const trimmed = body.trim();
  if (!trimmed) return { text: "", isTruncated: false, hiddenLines: 0 };

  const lines = rustLines(trimmed);
  const totalLines = lines.length;
  const totalChars = charCount(trimmed);
  if (totalLines <= maxLines && totalChars <= maxChars) {
    return { text: trimmed, isTruncated: false, hiddenLines: 0 };
  }

  const kept: string[] = [];
  let used = 0;
  let truncatedMidLine = false;
  for (const line of lines.slice(0, maxLines)) {
    const sep = kept.length === 0 ? 0 : 1;
    const len = charCount(line);
    if (used + sep + len <= maxChars) {
      kept.push(line);
      used += sep + len;
    } else {
      const remaining = Math.max(0, maxChars - (used + sep));
      if (remaining > 0) {
        const partial = truncateLineToChars(line, remaining);
        if (partial) {
          kept.push(partial);
          truncatedMidLine = true;
        }
      }
      break;
    }
  }

  while (kept.length > 0 && kept[kept.length - 1].trim() === "") kept.pop();

  const hiddenLines = Math.max(0, totalLines - kept.length);
  const fenceCount = kept.filter((l) => l.trimStart().startsWith("```")).length;
  let text = kept.join("\n");
  if (fenceCount % 2 === 1) text += "\n```\n…";
  else if (truncatedMidLine) text += "…";
  else if (text) text += "\n…";

  return { text, isTruncated: true, hiddenLines };
}

function stripTrailingIdAtMetadata(raw: string): string {
  const trimmed = raw.trim();
  if (trimmed.endsWith(")")) {
    const idx = trimmed.lastIndexOf(" (id: ");
    if (idx >= 0 && trimmed.slice(idx + 6).includes(", at: ")) {
      return trimmed.slice(0, idx).trim();
    }
  }
  return trimmed;
}

function stripPrefixIgnoreCase(s: string, prefix: string): string | null {
  return s.slice(0, prefix.length).toLowerCase() === prefix.toLowerCase()
    ? s.slice(prefix.length)
    : null;
}

function nonEmptyTrimmed(s: string | null): string | null {
  const t = s?.trim();
  return t ? t : null;
}

function extractIssueNumberAndRest(clean: string): [string, string] | null {
  const after = stripPrefixIgnoreCase(clean, "Issue #");
  if (after == null) return null;
  const digits = /^\d+/.exec(after)?.[0];
  if (!digits) return null;
  return [digits, after.slice(digits.length)];
}

function splitOnce(s: string, sep: string): [string, string] | null {
  const idx = s.indexOf(sep);
  return idx < 0 ? null : [s.slice(0, idx), s.slice(idx + sep.length)];
}

function extractBotInboxKeyParam(eventType: string, cleanTitle: string): string | null {
  const clean = cleanTitle.trim();
  if (!clean) return null;

  const stripped = (prefix: string) => nonEmptyTrimmed(stripPrefixIgnoreCase(clean, prefix));
  let extracted: string | null = null;
  switch (eventType.toLowerCase()) {
    case "session_finished":
      extracted = stripped("Session finished:");
      break;
    case "session_created":
      extracted = stripped("Session created:");
      break;
    case "session_failed":
      extracted = stripped("Session failed:");
      break;
    case "session_interrupted":
      extracted = stripped("Session interrupted:");
      break;
    case "issue_created":
    case "issue_updated":
    case "issue_deleted":
    case "issue_reordered": {
      const parts = extractIssueNumberAndRest(clean);
      const split = parts && splitOnce(parts[1], ": ");
      if (parts && split) {
        const title = split[1].trim();
        extracted = title ? `#${parts[0]} ${title}` : `#${parts[0]}`;
      }
      break;
    }
    case "issue_moved": {
      const parts = extractIssueNumberAndRest(clean);
      const afterMoved = parts && stripPrefixIgnoreCase(parts[1], " moved to ");
      const split = afterMoved != null ? splitOnce(afterMoved, ": ") : null;
      if (parts && split) {
        const status = split[0].trim();
        const title = split[1].trim();
        if (status) {
          extracted = title ? `#${parts[0]} → ${status}: ${title}` : `#${parts[0]} → ${status}`;
        }
      }
      break;
    }
    case "schedule_fired":
      extracted = stripped("Schedule fired:");
      break;
    case "app_started": {
      const rest =
        stripPrefixIgnoreCase(clean, "Horsie started (") ??
        stripPrefixIgnoreCase(clean, "Ti Agent started (");
      if (rest != null && rest.endsWith(")")) {
        const ver = rest.slice(0, -1).trim();
        if (ver) extracted = `Horsie ${ver}`;
      }
      break;
    }
    case "bot_resumed":
      extracted = stripped("Bot resumed:");
      break;
    default:
      break;
  }
  return extracted ?? clean;
}

/**
 * Parses numbered Bot Inbox lines of the form
 * `1. [SEVERITY][event_type] Title (id: ..., at: ...)` into 1-line summary items.
 */
export function parseBotInboxSummaryItems(body: string): BotInboxSummaryItem[] {
  const items: BotInboxSummaryItem[] = [];
  for (const line of rustLines(body)) {
    // Item headers start at column 0; body lines are indented.
    if (!line || /^\s/u.test(line)) continue;
    const digits = /^\d+/.exec(line)?.[0];
    if (!digits) continue;
    const rest = line.slice(digits.length);
    if (!rest.startsWith(". [")) continue;
    const sevSplit = splitOnce(rest.slice(3), "][");
    if (!sevSplit) continue;
    const evSplit = splitOnce(sevSplit[1], "]");
    if (!evSplit) continue;
    const severity = sevSplit[0].trim().toUpperCase();
    const eventType = evSplit[0].trim();
    if (!severity || !eventType) continue;
    const cleanTitle = stripTrailingIdAtMetadata(evSplit[1]);
    items.push({ severity, eventType, keyParam: extractBotInboxKeyParam(eventType, cleanTitle) });
  }
  return items;
}

function looksLikeUuid(s: string): boolean {
  return /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(s);
}

function scheduledWakeupTitle(inner: string): string {
  const base = "⏰ Scheduled wake-up";
  if (!inner) return base;
  if (inner.endsWith(")")) {
    const stripped = inner.slice(0, -1);
    const idx = stripped.lastIndexOf(" (");
    if (idx >= 0) {
      const label = stripped.slice(0, idx).trim();
      const id = stripped.slice(idx + 2).trim();
      if (label && id && !/\s/u.test(id)) return `${base}: ${label}`;
    }
  }
  return looksLikeUuid(inner) ? base : `${base}: ${inner}`;
}

/**
 * Detects automated event user messages (scheduled wake-ups, Bot Inbox digests/alerts) and
 * extracts a concise title plus the body below the header line. Returns `null` for regular user
 * messages, including ones that merely start with `[...]`.
 */
export function parseEventNotification(text: string): ParsedEventNotification | null {
  const nl = text.indexOf("\n");
  const firstLine = (nl < 0 ? text : text.slice(0, nl)).trim();
  const rest = nl < 0 ? "" : text.slice(nl + 1);
  if (!firstLine.startsWith("[") || !firstLine.endsWith("]") || firstLine.length < 2) return null;
  const inner = firstLine.slice(1, -1);
  const body = rest.replace(/^[\r\n]+/, "").trimEnd();

  const withPrefix = (prefix: string) => (inner.startsWith(prefix) ? inner.slice(prefix.length) : null);

  const wake = withPrefix("Scheduled wake-up:");
  if (wake != null) {
    return {
      kind: "ScheduledWakeup",
      title: scheduledWakeupTitle(wake.trim()),
      body,
      botInboxItems: [],
    };
  }

  const digest = withPrefix("Bot Inbox Digest:");
  if (digest != null) {
    const detail = digest.trim();
    return {
      kind: "BotInboxDigest",
      title: detail ? `📬 Bot Inbox Digest: ${detail}` : "📬 Bot Inbox Digest",
      body,
      botInboxItems: parseBotInboxSummaryItems(body),
    };
  }

  const urgent = withPrefix("Bot Inbox Urgent Wake-Up:");
  if (urgent != null) {
    const detail = urgent.trim();
    return {
      kind: "BotInboxUrgent",
      title: detail ? `📬 Bot Inbox Urgent Wake-Up: ${detail}` : "📬 Bot Inbox Urgent Wake-Up",
      body,
      botInboxItems: parseBotInboxSummaryItems(body),
    };
  }

  const other = withPrefix("Bot Inbox");
  if (other != null && (other.startsWith(":") || other.startsWith(" ")) && other.includes(":")) {
    return {
      kind: "BotInboxOther",
      title: `📬 ${inner.trim()}`,
      body,
      botInboxItems: parseBotInboxSummaryItems(body),
    };
  }

  return null;
}

/** "⏰ Scheduled wake-up: Backlog Watcher" → "Backlog Watcher"; null without a detail. */
export function eventTitleDetail(title: string): string | null {
  const idx = title.indexOf(": ");
  if (idx < 0) return null;
  const detail = title.slice(idx + 2).trim();
  return detail || null;
}

export function eventKindLabel(kind: EventNotificationKind): string {
  switch (kind) {
    case "ScheduledWakeup":
      return "wake-up";
    case "BotInboxDigest":
      return "inbox digest";
    case "BotInboxUrgent":
      return "urgent wake-up";
    case "BotInboxOther":
      return "inbox";
  }
}

export interface EventSummaryRow {
  severity: string | null;
  type: string;
  key: string | null;
}

/** One line per event (severity, type, key field), like desktop and iOS. */
export function eventSummaryRows(event: ParsedEventNotification): EventSummaryRow[] {
  if (isBotInboxKind(event.kind) && event.botInboxItems.length > 0) {
    return event.botInboxItems.map((item) => ({
      severity: item.severity,
      type: item.eventType.replace(/_/g, " "),
      key: item.keyParam,
    }));
  }
  return [{ severity: null, type: eventKindLabel(event.kind), key: eventTitleDetail(event.title) }];
}

// ---- Activity ----

export type ActivityEntry =
  | { kind: "thought"; id: string; text: string; streaming: boolean }
  | {
      kind: "tool";
      id: string;
      call: ToolCall;
      result?: ToolResult;
      running: boolean;
      durationMs?: number;
    };

export type AskUserStatus =
  | { kind: "pending" }
  | { kind: "answered"; answer: string }
  | { kind: "declined" };

export type TimelineItem =
  | { type: "user"; id: string; message: Message; optimistic: boolean }
  | {
      type: "events";
      id: string;
      events: { message: Message; event: ParsedEventNotification; optimistic: boolean }[];
    }
  | { type: "system"; id: string; text: string }
  | {
      type: "activity";
      id: string;
      entries: ActivityEntry[];
      inProgress: boolean;
      liveStatus: string | null;
      pageCards: PageCardRef[];
    }
  | { type: "askUser"; id: string; prompt: string; status: AskUserStatus }
  | {
      type: "assistant";
      id: string;
      /** Committed source message; absent while the text is still streaming. */
      message?: Message;
      /** Text / Image / File blocks in emitted order. */
      blocks: ContentBlock[];
      /** Show timestamp / usage / fork for the message (its last text segment only). */
      showMeta: boolean;
      streaming: boolean;
      pageIds: string[];
    };

export function compactPreview(s: string, maxChars: number): string {
  const lines = rustLines(s);
  let line = "";
  for (let i = lines.length - 1; i >= 0; i--) {
    if (lines[i].trim()) {
      line = lines[i].trim();
      break;
    }
  }
  return charCount(line) > maxChars ? `${takeChars(line, maxChars)}…` : line;
}

/** Concise group summary, e.g. `1 thought · 3 tool calls` or `1 tool call (bash)`. */
export function activitySummary(entries: ActivityEntry[]): string {
  let thoughts = 0;
  const tools: string[] = [];
  for (const e of entries) {
    if (e.kind === "thought") thoughts += 1;
    else tools.push(formatToolDisplayName(e.call.name));
  }
  const parts: string[] = [];
  if (thoughts > 0) parts.push(thoughts === 1 ? "1 thought" : `${thoughts} thoughts`);
  if (tools.length === 1) parts.push(`1 tool call (${tools[0]})`);
  else if (tools.length > 1) parts.push(`${tools.length} tool calls`);
  return parts.length > 0 ? parts.join(" · ") : "Activity";
}

export function activityErrorCount(entries: ActivityEntry[]): number {
  return entries.filter((e) => e.kind === "tool" && Boolean(e.result?.isError)).length;
}

export function isAskUserToolName(name: string): boolean {
  return (
    name === "ask_user" ||
    name === "mcp_horsie_ask_user" ||
    name === "mcp_ti_ask_user" ||
    name.endsWith("__ask_user")
  );
}

function toolResultText(result: ToolResult): string {
  return result.content
    .filter((b): b is Extract<ContentBlock, { type: "Text" }> => b.type === "Text")
    .map((b) => b.value.text)
    .join("\n");
}

interface AskUserOption {
  id: string;
  label: string;
}

function parseAskUserArgs(args: unknown): { prompt: string; options: AskUserOption[] } {
  const obj = (args && typeof args === "object" ? args : {}) as Record<string, unknown>;
  const prompt = typeof obj.prompt === "string" ? obj.prompt : "Please provide input:";
  const options: AskUserOption[] = [];
  if (Array.isArray(obj.options)) {
    for (const o of obj.options) {
      const rec = (o && typeof o === "object" ? o : {}) as Record<string, unknown>;
      if (typeof rec.id === "string" && typeof rec.label === "string") {
        options.push({ id: rec.id, label: rec.label });
      }
    }
  }
  return { prompt, options };
}

export function formatAskUserResult(raw: string, options: AskUserOption[]): AskUserStatus {
  const trimmed = raw.trim();
  if (trimmed.startsWith("User declined") || trimmed === "(declined)") return { kind: "declined" };
  const body = trimmed.startsWith("User answered: ")
    ? trimmed.slice("User answered: ".length)
    : trimmed;
  if (!body || body === "(no response)" || body === "(declined)") return { kind: "declined" };
  const answer = body
    .split(" — ")
    .map((segment) =>
      segment
        .split(", ")
        .map((token) => options.find((o) => o.id === token)?.label ?? token)
        .join(", "),
    )
    .join(" — ");
  return { kind: "answered", answer };
}

function liveToolStatus(call: ToolCall): string {
  const brief = compactPreview(summarizeToolArgs(call.name, call.arguments), 72);
  const name = formatToolDisplayName(call.name);
  return brief ? `${name}: ${brief}` : name;
}

export interface CommittedTimeline {
  readonly items: readonly TimelineItem[];
  /** Index of the first item belonging to the current (latest) turn. */
  readonly currentTurnStartIdx: number;
  readonly anchor: string;
  readonly groupCount: number;
  readonly textCount: number;
  readonly committedToolIds: ReadonlySet<string>;
  /** Unresolved ask_user items in the current turn, keyed by item id (`ask-${call.id}`). */
  readonly unresolvedAskUsers: ReadonlyMap<string, { callId: string; options: AskUserOption[] }>;
}

export interface LiveTimelineInput {
  streaming?: StreamingTurn | null;
  /** The session turn is running (tool calls without results in the current turn spin). */
  isRunning?: boolean;
}

export interface BuildTimelineInput extends LiveTimelineInput {
  messages: Message[];
  optimisticIds?: ReadonlySet<string>;
}

/**
 * Projects committed transcript messages into timeline items independent of live streaming deltas.
 * Memoize this on `(messages, optimisticIds)` so historical items keep stable object references
 * across streaming updates.
 */
export function buildCommittedTimeline(
  messages: Message[],
  optimisticIds?: ReadonlySet<string>,
): CommittedTimeline {
  const toolResults = new Map<string, ToolResult>();
  for (const msg of messages) {
    for (const block of msg.content) {
      if (block.type === "ToolResult") toolResults.set(block.value.toolCallId, block.value);
    }
  }

  // Index of the last user message: tool calls after it belong to the current turn.
  let lastUserIdx = -1;
  messages.forEach((m, i) => {
    if (m.role === "User") lastUserIdx = i;
  });

  const items: TimelineItem[] = [];
  let currentTurnStartIdx = 0;
  let anchor = "start";
  let groupCount = 0;
  let textCount = 0;
  const committedToolIds = new Set<string>();
  const unresolvedAskUsers = new Map<string, { callId: string; options: AskUserOption[] }>();

  const startTurn = (id: string) => {
    anchor = id;
    groupCount = 0;
    textCount = 0;
  };

  const lastItem = () => items[items.length - 1];

  const flushEntries = (entries: ActivityEntry[]) => {
    if (entries.length === 0) return;
    const last = lastItem();
    if (last?.type === "activity") {
      last.entries.push(...entries);
    } else {
      items.push({
        type: "activity",
        id: `activity-${anchor}-${groupCount++}`,
        entries: [...entries],
        inProgress: false,
        liveStatus: null,
        pageCards: [],
      });
    }
    entries.length = 0;
  };

  const flushBlocks = (msg: Message | undefined, blocks: ContentBlock[], streamingText: boolean) => {
    if (blocks.length === 0) return;
    const pageIds: string[] = [];
    for (const b of blocks) {
      if (b.type !== "Text") continue;
      for (const pid of extractPageIdsFromText(b.value.text)) {
        if (!pageIds.includes(pid)) pageIds.push(pid);
      }
    }
    items.push({
      type: "assistant",
      id: `text-${anchor}-${textCount++}`,
      message: msg,
      blocks: [...blocks],
      showMeta: false,
      streaming: streamingText,
      pageIds,
    });
    blocks.length = 0;
  };

  messages.forEach((msg, msgIdx) => {
    if (msg.role === "Tool") return;

    if (msg.role === "System") {
      const text = msg.content
        .filter((b): b is Extract<ContentBlock, { type: "Text" }> => b.type === "Text")
        .map((b) => b.value.text)
        .join("\n\n")
        .trim();
      if (text) items.push({ type: "system", id: `system-${msg.id}`, text });
      return;
    }

    if (msg.role === "User") {
      startTurn(msg.id);
      const optimistic = optimisticIds?.has(msg.id) ?? false;
      const hasAttachments = msg.content.some((b) => b.type === "Image" || b.type === "File");
      const text = msg.content
        .filter((b): b is Extract<ContentBlock, { type: "Text" }> => b.type === "Text")
        .map((b) => b.value.text)
        .join("\n");
      const event = hasAttachments ? null : parseEventNotification(text);
      if (event) {
        const last = lastItem();
        const entry = { message: msg, event, optimistic };
        if (last?.type === "events") last.events.push(entry);
        else items.push({ type: "events", id: `events-${msg.id}`, events: [entry] });
      } else {
        items.push({ type: "user", id: `user-${msg.id}`, message: msg, optimistic });
      }
      if (msgIdx === lastUserIdx) currentTurnStartIdx = items.length;
      return;
    }

    // Assistant
    const entries: ActivityEntry[] = [];
    const blocks: ContentBlock[] = [];
    const firstTextIdx = items.length;
    const inCurrentTurn = msgIdx > lastUserIdx;
    msg.content.forEach((block, blockIdx) => {
      switch (block.type) {
        case "Thinking":
          if (!block.value.text.trim()) return;
          flushBlocks(msg, blocks, false);
          entries.push({
            kind: "thought",
            id: `${msg.id}-th-${blockIdx}`,
            text: block.value.text,
            streaming: false,
          });
          return;
        case "ToolCall": {
          const call = block.value;
          committedToolIds.add(call.id);
          flushBlocks(msg, blocks, false);
          if (isAskUserToolName(call.name)) {
            flushEntries(entries);
            const { prompt, options } = parseAskUserArgs(call.arguments);
            const result = toolResults.get(call.id);
            const status: AskUserStatus = result
              ? formatAskUserResult(toolResultText(result), options)
              : { kind: "declined" };
            const id = `ask-${call.id}`;
            if (!result && inCurrentTurn) {
              unresolvedAskUsers.set(id, { callId: call.id, options });
            }
            items.push({ type: "askUser", id, prompt, status });
            return;
          }
          const result = toolResults.get(call.id);
          entries.push({
            kind: "tool",
            id: call.id || `${msg.id}-tc-${blockIdx}`,
            call,
            result,
            running: false,
          });
          return;
        }
        case "Text":
          if (!block.value.text.trim()) return;
          flushEntries(entries);
          blocks.push(block);
          return;
        case "Image":
        case "File":
          flushEntries(entries);
          blocks.push(block);
          return;
        default:
          return;
      }
    });
    flushEntries(entries);
    flushBlocks(msg, blocks, false);

    // Timestamp / usage / fork go on the message's last text segment.
    for (let i = items.length - 1; i >= firstTextIdx; i--) {
      const it = items[i];
      if (it.type === "assistant" && it.message === msg) {
        it.showMeta = true;
        break;
      }
    }
  });

  // Finalize page cards and per-turn page ID deduplication across committed history.
  let turnSeen = new Set<string>();
  for (const item of items) {
    if (item.type === "user" || item.type === "events") {
      turnSeen = new Set();
      continue;
    }
    if (item.type === "assistant") {
      // Only link pages not already shown earlier in the turn (desktop `page_ids_seen_earlier_in_turn`).
      item.pageIds = item.pageIds.filter((pid) => !turnSeen.has(pid));
      for (const pid of item.pageIds) turnSeen.add(pid);
      continue;
    }
    if (item.type !== "activity") continue;

    const cards: PageCardRef[] = [];
    for (const e of item.entries) {
      if (e.kind !== "tool") continue;
      const card = extractPageCardFromTool(e.call, e.result);
      if (card && !turnSeen.has(card.pageId)) {
        turnSeen.add(card.pageId);
        cards.push(card);
      }
    }
    item.pageCards = cards;
  }

  return {
    items,
    currentTurnStartIdx,
    anchor,
    groupCount,
    textCount,
    committedToolIds,
    unresolvedAskUsers,
  };
}

/**
 * Overlays live streaming state onto a memoized committed timeline without mutating any committed
 * items. Historical items (and unchanged items in the current turn) keep exact object identity so
 * `React.memo` skips re-rendering them on every streaming delta.
 */
export function applyLiveTimeline(
  committed: CommittedTimeline,
  { streaming = null, isRunning = false }: LiveTimelineInput = {},
): TimelineItem[] {
  const turnActive = isRunning || streaming != null;
  if (!turnActive) {
    return committed.items as TimelineItem[];
  }

  const liveCalls = new Map((streaming?.toolCalls ?? []).map((tc) => [tc.call.id, tc]));
  const items: TimelineItem[] = [...committed.items];
  const clonedIndices = new Set<number>();
  const isFresh = (idx: number) => idx >= committed.items.length || clonedIndices.has(idx);

  let groupCount = committed.groupCount;
  let textCount = committed.textCount;
  const anchor = committed.anchor;

  // Update unresolved committed items in the current turn without mutating `committed.items`.
  for (let idx = committed.currentTurnStartIdx; idx < committed.items.length; idx++) {
    const item = items[idx];
    if (item.type === "askUser") {
      const unresolved = committed.unresolvedAskUsers.get(item.id);
      if (!unresolved) continue;
      const liveResult = liveCalls.get(unresolved.callId)?.result;
      const status: AskUserStatus = liveResult
        ? formatAskUserResult(toolResultText(liveResult), unresolved.options)
        : { kind: "pending" };
      items[idx] = { ...item, status };
      clonedIndices.add(idx);
      continue;
    }
    if (item.type === "activity") {
      let entriesChanged = false;
      const nextEntries = item.entries.map((entry) => {
        if (entry.kind !== "tool") return entry;
        const live = liveCalls.get(entry.call.id);
        const result = entry.result ?? live?.result;
        const running = !result;
        const durationMs =
          live?.finishedAt != null ? live.finishedAt - live.startedAt : entry.durationMs;
        if (
          result !== entry.result ||
          running !== entry.running ||
          durationMs !== entry.durationMs
        ) {
          entriesChanged = true;
          return { ...entry, result, running, durationMs };
        }
        return entry;
      });
      if (entriesChanged) {
        items[idx] = { ...item, entries: nextEntries };
        clonedIndices.add(idx);
      }
    }
  }

  const flushLiveEntries = (entries: ActivityEntry[]) => {
    if (entries.length === 0) return;
    const lastIdx = items.length - 1;
    const last = lastIdx >= 0 ? items[lastIdx] : undefined;
    if (last?.type === "activity") {
      if (isFresh(lastIdx)) {
        last.entries.push(...entries);
      } else {
        items[lastIdx] = { ...last, entries: [...last.entries, ...entries] };
        clonedIndices.add(lastIdx);
      }
    } else {
      items.push({
        type: "activity",
        id: `activity-${anchor}-${groupCount++}`,
        entries: [...entries],
        inProgress: false,
        liveStatus: null,
        pageCards: [],
      });
    }
    entries.length = 0;
  };

  // ---- Live streaming turn ----
  if (streaming) {
    const liveEntries: ActivityEntry[] = [];
    if (streaming.thinking.trim()) {
      liveEntries.push({
        kind: "thought",
        id: "live-thought",
        text: streaming.thinking,
        streaming: true,
      });
    }
    for (const tc of streaming.toolCalls) {
      if (committed.committedToolIds.has(tc.call.id)) continue;
      if (isAskUserToolName(tc.call.name)) {
        flushLiveEntries(liveEntries);
        const { prompt, options } = parseAskUserArgs(tc.call.arguments);
        const status: AskUserStatus = tc.result
          ? formatAskUserResult(toolResultText(tc.result), options)
          : { kind: "pending" };
        items.push({ type: "askUser", id: `ask-${tc.call.id}`, prompt, status });
        continue;
      }
      liveEntries.push({
        kind: "tool",
        id: tc.call.id,
        call: tc.call,
        result: tc.result,
        running: !tc.result,
        durationMs: tc.finishedAt != null ? tc.finishedAt - tc.startedAt : undefined,
      });
    }
    flushLiveEntries(liveEntries);

    const hasText = streaming.text.trim().length > 0;
    const last = items[items.length - 1];
    const waitingOnUser = last?.type === "askUser" && last.status.kind === "pending";
    if (!hasText && last?.type !== "activity" && !waitingOnUser) {
      // Nothing streamed yet: an empty in-progress group holds the spot the activity will use.
      items.push({
        type: "activity",
        id: `activity-${anchor}-${groupCount++}`,
        entries: [],
        inProgress: true,
        liveStatus: "Working…",
        pageCards: [],
      });
    }
    if (hasText) {
      const pageIds: string[] = [];
      for (const pid of extractPageIdsFromText(streaming.text)) {
        if (!pageIds.includes(pid)) pageIds.push(pid);
      }
      items.push({
        type: "assistant",
        id: `text-${anchor}-${textCount++}`,
        message: undefined,
        blocks: [{ type: "Text", value: { text: streaming.text } }],
        showMeta: false,
        streaming: true,
        pageIds,
      });
    }
  }

  // ---- Finalize current turn: in-progress state, live status, page cards ----
  const turnSeen = new Set<string>();
  const lastIdx = items.length - 1;
  for (let idx = committed.currentTurnStartIdx; idx <= lastIdx; idx++) {
    const item = items[idx];
    if (item.type === "assistant") {
      if (item.streaming) {
        item.pageIds = item.pageIds.filter((pid) => !turnSeen.has(pid));
      }
      for (const pid of item.pageIds) turnSeen.add(pid);
      continue;
    }
    if (item.type !== "activity") continue;

    const fresh = isFresh(idx);
    let pageCards = item.pageCards;
    if (fresh) {
      const cards: PageCardRef[] = [];
      for (const e of item.entries) {
        if (e.kind !== "tool") continue;
        const card = extractPageCardFromTool(e.call, e.result);
        if (card && !turnSeen.has(card.pageId)) {
          turnSeen.add(card.pageId);
          cards.push(card);
        }
      }
      pageCards = cards;
    } else {
      for (const card of item.pageCards) turnSeen.add(card.pageId);
    }

    let running: ToolCall | null = null;
    let liveThought: string | null = null;
    for (const e of item.entries) {
      if (e.kind === "tool" && e.running) running = e.call;
      else if (e.kind === "thought" && e.streaming) liveThought = e.text;
    }
    let inProgress = false;
    let liveStatus: string | null = null;
    if (running) {
      inProgress = true;
      liveStatus = liveToolStatus(running);
    } else if (liveThought != null) {
      inProgress = true;
      liveStatus = `Thinking: ${compactPreview(liveThought, 64)}`;
    } else if (item.entries.length === 0) {
      inProgress = true;
      liveStatus = item.liveStatus;
    } else if (idx === lastIdx) {
      // Keep the trailing activity group spinning while the turn is still running (including
      // between a ToolResult commit and the next streaming delta when `streaming` is null).
      inProgress = true;
      liveStatus = item.liveStatus ?? "Working…";
    }

    if (fresh) {
      item.pageCards = pageCards;
      item.inProgress = inProgress;
      item.liveStatus = liveStatus;
    } else if (inProgress !== item.inProgress || liveStatus !== item.liveStatus) {
      items[idx] = { ...item, inProgress, liveStatus };
      clonedIndices.add(idx);
    }
  }

  return items;
}

/**
 * Converts the transcript (committed messages + live streaming buffers) into timeline items.
 *
 * Item ids are anchored on the turn's user message so a live activity group/text keeps its React
 * key (and expand state) when the turn commits.
 */
export function buildTimeline({
  messages,
  optimisticIds,
  streaming = null,
  isRunning = false,
}: BuildTimelineInput): TimelineItem[] {
  const committed = buildCommittedTimeline(messages, optimisticIds);
  return applyLiveTimeline(committed, { streaming, isRunning });
}
