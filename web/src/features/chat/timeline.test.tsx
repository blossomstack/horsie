import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import {
  HorsieApiClient,
  HorsieEventStream,
  type ContentBlock,
  type Message,
  type Session,
  type ToolCall,
  type ToolResult,
} from "../../api";
import { AppStoreProvider, RouterProvider } from "../../state";
import { ActivityGroup } from "./ActivityGroup";
import { ChatView } from "./ChatView";
import { EventCard, EventGroup } from "./EventCard";
import { AssistantTextItem, TimelineItemView, UserMessageItem } from "./MessageItem";
import {
  activityErrorCount,
  activitySummary,
  applyLiveTimeline,
  buildCommittedTimeline,
  buildNotificationPreview,
  buildTimeline,
  compactPreview,
  eventSummaryRows,
  formatAskUserResult,
  parseBotInboxSummaryItems,
  parseEventNotification,
  type ActivityEntry,
  type TimelineItem,
} from "./timeline";
import type { StreamingTurn } from "./types";

// ---- Fixtures ----

const T0 = "2026-06-01T10:00:00Z";

function text(t: string): ContentBlock {
  return { type: "Text", value: { text: t } };
}
function thinking(t: string): ContentBlock {
  return { type: "Thinking", value: { text: t } } as ContentBlock;
}
function call(id: string, name: string, args: unknown = {}): ToolCall {
  return { id, name, arguments: args } as ToolCall;
}
function toolCallBlock(id: string, name: string, args: unknown = {}): ContentBlock {
  return { type: "ToolCall", value: call(id, name, args) };
}
function result(id: string, out: string, isError = false, toolName = "bash"): ToolResult {
  return { toolCallId: id, toolName, content: [text(out)], isError };
}
function msg(id: string, role: Message["role"], content: ContentBlock[], extra: Partial<Message> = {}): Message {
  return { id, role, content, createdAt: T0, ...extra };
}
function toolMsg(id: string, res: ToolResult): Message {
  return msg(id, "Tool", [{ type: "ToolResult", value: res }]);
}

const DIGEST = [
  "[Bot Inbox Digest: 3 new events]",
  "",
  "1. [URGENT][session_failed] Session failed: Deploy pipeline (id: 1a, at: 2026-06-01T10:00:00Z)",
  "   The deploy failed with exit code 1.",
  "2. [info][issue_moved] Issue #42 moved to review: Fix login (id: 2b, at: 2026-06-01T10:01:00Z)",
  "3. [LOW][app_started] Horsie started (v1.2.3) (id: 3c, at: 2026-06-01T10:02:00Z)",
].join("\n");

const WAKEUP = "[Scheduled wake-up: Backlog Watcher (sch-123)]\nCheck the backlog and triage new issues.";

function renderWithRouter(ui: React.ReactElement) {
  return render(<RouterProvider>{ui}</RouterProvider>);
}

function renderTimeline(items: TimelineItem[]) {
  return (
    <RouterProvider>
      {items.map((item) => (
        <TimelineItemView key={item.id} item={item} spaceId="sp-1" canFork onOpenLightbox={() => {}} />
      ))}
    </RouterProvider>
  );
}

// ---- Event parsing ----

describe("parseEventNotification (port of crates/app/src/timeline.rs)", () => {
  it("parses scheduled wake-ups and strips the trailing schedule id", () => {
    const parsed = parseEventNotification(WAKEUP);
    expect(parsed).toEqual({
      kind: "ScheduledWakeup",
      title: "⏰ Scheduled wake-up: Backlog Watcher",
      body: "Check the backlog and triage new issues.",
      botInboxItems: [],
    });
    expect(parseEventNotification("[Scheduled wake-up: 123e4567-e89b-12d3-a456-426614174000]")?.title).toBe(
      "⏰ Scheduled wake-up",
    );
    expect(parseEventNotification("[Scheduled wake-up:]")?.title).toBe("⏰ Scheduled wake-up");
    expect(parseEventNotification("[Scheduled wake-up: Daily (every day)]")?.title).toBe(
      "⏰ Scheduled wake-up: Daily (every day)",
    );
  });

  it("parses digest, urgent and other Bot Inbox headers with structured rows", () => {
    const digest = parseEventNotification(DIGEST);
    expect(digest?.kind).toBe("BotInboxDigest");
    expect(digest?.title).toBe("📬 Bot Inbox Digest: 3 new events");
    expect(digest?.botInboxItems).toEqual([
      { severity: "URGENT", eventType: "session_failed", keyParam: "Deploy pipeline" },
      { severity: "INFO", eventType: "issue_moved", keyParam: "#42 → review: Fix login" },
      { severity: "LOW", eventType: "app_started", keyParam: "Horsie v1.2.3" },
    ]);

    const urgent = parseEventNotification("[Bot Inbox Urgent Wake-Up: 1 urgent event]\n1. [URGENT][session_failed] Session failed: X (id: a, at: b)");
    expect(urgent?.kind).toBe("BotInboxUrgent");
    expect(urgent?.title).toBe("📬 Bot Inbox Urgent Wake-Up: 1 urgent event");

    const routine = parseEventNotification("[Bot Inbox Wake-Up: 1 notification]\n1. [INFO][space_message] Hi (id: a, at: b)");
    expect(routine?.kind).toBe("BotInboxOther");
    expect(routine?.title).toBe("📬 Bot Inbox Wake-Up: 1 notification");

    const other = parseEventNotification("[Bot Inbox Alert: something]\nbody");
    expect(other?.kind).toBe("BotInboxOther");
    expect(other?.title).toBe("📬 Bot Inbox Alert: something");
  });

  it("returns null for regular messages, bare [Bot Inbox] and unrelated brackets", () => {
    expect(parseEventNotification("hello")).toBeNull();
    expect(parseEventNotification("[Bot Inbox]")).toBeNull();
    expect(parseEventNotification("[Bot Inboxes: x]")).toBeNull();
    expect(parseEventNotification("[note] do this")).toBeNull();
    expect(parseEventNotification("[]")).toBeNull();
    expect(parseEventNotification("")).toBeNull();
  });

  it("extracts key params per event type and skips indented / malformed lines", () => {
    const items = parseBotInboxSummaryItems(
      [
        "1. [WARNING][issue_created] Issue #7: New thing (id: x, at: y)",
        "   2. [INFO][indented] ignored",
        "3. [INFO] missing type",
        "4. [][x] empty severity",
        "5. [INFO][unknown_type] Something else (id: q, at: r)",
        "6. [INFO][session_finished] Session finished: (id: q, at: r)",
        "7. [INFO][issue_moved] Issue #9 moved to : no status (id: q, at: r)",
      ].join("\n"),
    );
    expect(items).toEqual([
      { severity: "WARNING", eventType: "issue_created", keyParam: "#7 New thing" },
      { severity: "INFO", eventType: "unknown_type", keyParam: "Something else" },
      { severity: "INFO", eventType: "session_finished", keyParam: "Session finished:" },
      { severity: "INFO", eventType: "issue_moved", keyParam: "Issue #9 moved to : no status" },
    ]);
  });

  it("builds summary rows: one per inbox item, or kind + title detail", () => {
    expect(eventSummaryRows(parseEventNotification(WAKEUP)!)).toEqual([
      { severity: null, type: "wake-up", key: "Backlog Watcher" },
    ]);
    expect(eventSummaryRows(parseEventNotification(DIGEST)!)[0]).toEqual({
      severity: "URGENT",
      type: "session failed",
      key: "Deploy pipeline",
    });
    expect(eventSummaryRows(parseEventNotification("[Bot Inbox Digest:]\nfree text")!)).toEqual([
      { severity: null, type: "inbox digest", key: null },
    ]);
  });
});

describe("buildNotificationPreview", () => {
  it("returns short bodies intact", () => {
    expect(buildNotificationPreview("  a\nb  ", 100, 5)).toEqual({ text: "a\nb", isTruncated: false, hiddenLines: 0 });
    expect(buildNotificationPreview("   ", 100, 5)).toEqual({ text: "", isTruncated: false, hiddenLines: 0 });
  });

  it("truncates by lines and reports hidden lines", () => {
    const body = ["1", "2", "3", "4", "5"].join("\n");
    expect(buildNotificationPreview(body, 100, 2)).toEqual({ text: "1\n2\n…", isTruncated: true, hiddenLines: 3 });
  });

  it("truncates mid-line on a word boundary", () => {
    const p = buildNotificationPreview("alpha beta gamma delta epsilon", 20, 5);
    expect(p.isTruncated).toBe(true);
    expect(p.text).toBe("alpha beta gamma…");
  });

  it("closes an unclosed code fence", () => {
    const body = ["```", "code 1", "code 2", "code 3", "```"].join("\n");
    const p = buildNotificationPreview(body, 100, 3);
    expect(p.text).toBe("```\ncode 1\ncode 2\n```\n…");
    expect(p.hiddenLines).toBe(2);
  });
});

// ---- Timeline projection ----

describe("buildTimeline", () => {
  it("groups thoughts and tool calls across adjacent tool-only assistant messages", () => {
    const items = buildTimeline({
      messages: [
        msg("u1", "User", [text("do it")]),
        msg("a1", "Assistant", [thinking("plan"), toolCallBlock("c1", "bash", { command: "ls" })]),
        toolMsg("t1", result("c1", "files")),
        msg("a2", "Assistant", [toolCallBlock("c2", "read", { path: "a.txt" })]),
        toolMsg("t2", result("c2", "boom", true, "read")),
        msg("a3", "Assistant", [thinking("done"), text("All done")], {
          usage: { inputTokens: 1200, outputTokens: 30 } as Message["usage"],
        }),
      ],
    });
    expect(items.map((i) => i.type)).toEqual(["user", "activity", "assistant"]);
    const group = items[1] as Extract<TimelineItem, { type: "activity" }>;
    expect(group.entries.map((e) => (e.kind === "tool" ? e.call.id : e.kind))).toEqual([
      "thought",
      "c1",
      "c2",
      "thought",
    ]);
    expect(group.inProgress).toBe(false);
    expect(activitySummary(group.entries)).toBe("2 thoughts · 2 tool calls");
    expect(activityErrorCount(group.entries)).toBe(1);
    const assistant = items[2] as Extract<TimelineItem, { type: "assistant" }>;
    expect(assistant.showMeta).toBe(true);
    expect(assistant.message?.id).toBe("a3");
  });

  it("keeps text as a boundary and puts meta only on the message's last text segment", () => {
    const items = buildTimeline({
      messages: [
        msg("u1", "User", [text("hi")]),
        msg("a1", "Assistant", [text("First"), toolCallBlock("c1", "bash", { command: "ls" }), text("Second")]),
        toolMsg("t1", result("c1", "ok")),
      ],
    });
    expect(items.map((i) => i.type)).toEqual(["user", "assistant", "activity", "assistant"]);
    expect((items[1] as Extract<TimelineItem, { type: "assistant" }>).showMeta).toBe(false);
    expect((items[3] as Extract<TimelineItem, { type: "assistant" }>).showMeta).toBe(true);
  });

  it("does not merge activity across a user message", () => {
    const items = buildTimeline({
      messages: [
        msg("a0", "Assistant", [toolCallBlock("c0", "bash", { command: "a" })]),
        toolMsg("t0", result("c0", "x")),
        msg("u1", "User", [text("next")]),
        msg("a1", "Assistant", [toolCallBlock("c1", "bash", { command: "b" })]),
        toolMsg("t1", result("c1", "y")),
      ],
    });
    expect(items.map((i) => i.type)).toEqual(["activity", "user", "activity"]);
    expect(items.map((i) => i.id)).toEqual(["activity-start-0", "user-u1", "activity-u1-0"]);
  });

  it("groups consecutive event messages and breaks on human messages", () => {
    const items = buildTimeline({
      messages: [
        msg("e1", "User", [text(WAKEUP)]),
        msg("e2", "User", [text(DIGEST)]),
        msg("u1", "User", [text("[note] not an event")]),
        msg("e3", "User", [text(WAKEUP)]),
      ],
      optimisticIds: new Set(["e3"]),
    });
    expect(items.map((i) => i.type)).toEqual(["events", "user", "events"]);
    const first = items[0] as Extract<TimelineItem, { type: "events" }>;
    expect(first.events.map((e) => e.message.id)).toEqual(["e1", "e2"]);
    expect(first.id).toBe("events-e1");
    expect((items[2] as Extract<TimelineItem, { type: "events" }>).events[0].optimistic).toBe(true);
  });

  it("renders event-looking messages with attachments as normal user bubbles", () => {
    const items = buildTimeline({
      messages: [
        msg("u1", "User", [
          text(WAKEUP),
          { type: "File", value: { id: "f1", filename: "a.txt", mediaType: "text/plain", sizeBytes: 3 } } as ContentBlock,
        ]),
      ],
    });
    expect(items[0].type).toBe("user");
  });

  it("marks tool calls without results in the running turn as in progress", () => {
    const messages = [
      msg("u1", "User", [text("go")]),
      msg("a1", "Assistant", [toolCallBlock("c1", "bash", { command: "sleep 5" })]),
    ];
    const running = buildTimeline({ messages, isRunning: true });
    const group = running[1] as Extract<TimelineItem, { type: "activity" }>;
    expect(group.inProgress).toBe(true);
    expect(group.liveStatus).toContain("sleep 5");

    // Same history after the turn ended (e.g. interrupted): no spinner.
    const idle = buildTimeline({ messages });
    expect((idle[1] as Extract<TimelineItem, { type: "activity" }>).inProgress).toBe(false);
  });

  it("appends live thinking and tool calls to the trailing group and keeps its id on commit", () => {
    const base = [
      msg("u1", "User", [text("go")]),
      msg("a1", "Assistant", [toolCallBlock("c1", "bash", { command: "ls" })]),
      toolMsg("t1", result("c1", "ok")),
    ];
    const streaming: StreamingTurn = {
      thinking: "Considering the next step",
      text: "",
      toolCalls: [{ call: call("c2", "read", { path: "b.txt" }), startedAt: 1 }],
      startedAt: 0,
    };
    const live = buildTimeline({ messages: base, streaming, isRunning: true });
    expect(live.map((i) => i.type)).toEqual(["user", "activity"]);
    const liveGroup = live[1] as Extract<TimelineItem, { type: "activity" }>;
    expect(liveGroup.id).toBe("activity-u1-0");
    expect(liveGroup.entries).toHaveLength(3);
    expect(liveGroup.inProgress).toBe(true);

    const committed = buildTimeline({
      messages: [...base, msg("a2", "Assistant", [thinking("Considering"), toolCallBlock("c2", "read", { path: "b.txt" })]), toolMsg("t2", result("c2", "x"))],
    });
    expect(committed[1].id).toBe(liveGroup.id);
    expect((committed[1] as Extract<TimelineItem, { type: "activity" }>).inProgress).toBe(false);
  });

  it("does not duplicate live tool calls that are already committed", () => {
    const items = buildTimeline({
      messages: [msg("u1", "User", [text("go")]), msg("a1", "Assistant", [toolCallBlock("c1", "bash", { command: "ls" })])],
      streaming: { thinking: "", text: "", toolCalls: [{ call: call("c1", "bash", { command: "ls" }), startedAt: 0 }], startedAt: 0 },
      isRunning: true,
    });
    expect((items[1] as Extract<TimelineItem, { type: "activity" }>).entries).toHaveLength(1);
  });

  it("shows a placeholder in-progress group before anything streams, and live text after it", () => {
    const empty = buildTimeline({
      messages: [msg("u1", "User", [text("go")])],
      streaming: { thinking: "", text: "", toolCalls: [], startedAt: 0 },
      isRunning: true,
    });
    expect(empty.map((i) => i.type)).toEqual(["user", "activity"]);
    expect((empty[1] as Extract<TimelineItem, { type: "activity" }>).entries).toHaveLength(0);
    expect((empty[1] as Extract<TimelineItem, { type: "activity" }>).inProgress).toBe(true);

    const withText = buildTimeline({
      messages: [msg("u1", "User", [text("go")])],
      streaming: { thinking: "", text: "Hello", toolCalls: [], startedAt: 0 },
      isRunning: true,
    });
    expect(withText.map((i) => i.type)).toEqual(["user", "assistant"]);
    const live = withText[1] as Extract<TimelineItem, { type: "assistant" }>;
    expect(live.streaming).toBe(true);
    expect(live.id).toBe("text-u1-0");

    const committed = buildTimeline({ messages: [msg("u1", "User", [text("go")]), msg("a1", "Assistant", [text("Hello")])] });
    expect(committed[1].id).toBe(live.id);
  });

  it("places page cards below the group / text and dedupes them within a turn", () => {
    const pageResult: ToolResult = {
      toolCallId: "p1",
      toolName: "horsie_page",
      content: [text(JSON.stringify({ page: { id: "pg-1", title: "Report" } }))],
      isError: false,
    };
    const items = buildTimeline({
      messages: [
        msg("u1", "User", [text("publish")]),
        msg("a1", "Assistant", [toolCallBlock("p1", "horsie_page", { action: "publish", title: "Report" })]),
        toolMsg("t1", pageResult),
        msg("a2", "Assistant", [text("See horsie://page/pg-1 and horsie://page/pg-2 and horsie://page/pg-2")]),
        msg("u2", "User", [text("again")]),
        msg("a3", "Assistant", [text("Still horsie://page/pg-1")]),
      ],
    });
    const group = items[1] as Extract<TimelineItem, { type: "activity" }>;
    expect(group.pageCards).toEqual([{ pageId: "pg-1", title: "Report", summary: undefined, action: "publish" }]);
    expect((items[2] as Extract<TimelineItem, { type: "assistant" }>).pageIds).toEqual(["pg-2"]);
    // New turn: the page can be linked again.
    expect((items[4] as Extract<TimelineItem, { type: "assistant" }>).pageIds).toEqual(["pg-1"]);
  });

  it("keeps ask_user standalone with its resolved answer", () => {
    const items = buildTimeline({
      messages: [
        msg("u1", "User", [text("hi")]),
        msg("a1", "Assistant", [
          toolCallBlock("c1", "bash", { command: "ls" }),
          toolCallBlock("q1", "mcp__horsie__ask_user", { prompt: "Pick one", options: [{ id: "a", label: "Alpha" }] }),
        ]),
        toolMsg("t1", result("c1", "ok")),
        toolMsg("t2", result("q1", "User answered: a", false, "ask_user")),
      ],
    });
    expect(items.map((i) => i.type)).toEqual(["user", "activity", "askUser"]);
    expect(items[2]).toMatchObject({ prompt: "Pick one", status: { kind: "answered", answer: "Alpha" } });
    expect(formatAskUserResult("User declined to answer", [])).toEqual({ kind: "declined" });
    expect(formatAskUserResult("(no response)", [])).toEqual({ kind: "declined" });
  });

  it("renders live ask_user tool calls as standalone AskUserRecord items matching committed id", () => {
    const base = [msg("u1", "User", [text("hi")])];
    const askCall = call("q1", "mcp__ti__ask_user", {
      prompt: "Proceed?",
      options: [{ id: "yes", label: "Yes" }],
    });
    const live = buildTimeline({
      messages: base,
      streaming: {
        thinking: "Checking first",
        text: "",
        toolCalls: [
          { call: call("c1", "bash", { command: "ls" }), result: result("c1", "ok"), startedAt: 1, finishedAt: 2 },
          { call: askCall, startedAt: 3 },
        ],
        startedAt: 0,
      },
      isRunning: true,
    });
    // Live ask_user flushes preceding activity into its own group and sits standalone (no trailing Working… box).
    expect(live.map((i) => i.type)).toEqual(["user", "activity", "askUser"]);
    expect(live[2]).toEqual({
      type: "askUser",
      id: "ask-q1",
      prompt: "Proceed?",
      status: { kind: "pending" },
    });

    // When the assistant message commits (still waiting on user), id and shape stay identical.
    const committed = buildTimeline({
      messages: [
        ...base,
        msg("a1", "Assistant", [
          thinking("Checking first"),
          toolCallBlock("c1", "bash", { command: "ls" }),
          toolCallBlock("q1", "mcp__ti__ask_user", {
            prompt: "Proceed?",
            options: [{ id: "yes", label: "Yes" }],
          }),
        ]),
        toolMsg("t1", result("c1", "ok")),
      ],
      isRunning: true,
    });
    expect(committed.map((i) => i.type)).toEqual(["user", "activity", "askUser"]);
    expect(committed[2]).toEqual(live[2]);

    // If a live ask_user already received a result before commit, it shows answered + Working… placeholder.
    const liveAnswered = buildTimeline({
      messages: base,
      streaming: {
        thinking: "",
        text: "",
        toolCalls: [
          { call: askCall, result: result("q1", "User answered: yes", false, "ask_user"), startedAt: 1, finishedAt: 2 },
        ],
        startedAt: 0,
      },
      isRunning: true,
    });
    expect(liveAnswered.map((i) => i.type)).toEqual(["user", "askUser", "activity"]);
    expect(liveAnswered[1]).toEqual({
      type: "askUser",
      id: "ask-q1",
      prompt: "Proceed?",
      status: { kind: "answered", answer: "Yes" },
    });
    expect((liveAnswered[2] as Extract<TimelineItem, { type: "activity" }>).entries).toHaveLength(0);
  });

  it("keeps Working… placeholder when streaming text is whitespace-only", () => {
    const base = [msg("u1", "User", [text("go")])];
    const wsOnly = buildTimeline({
      messages: base,
      streaming: { thinking: "", text: "  \n\n\t ", toolCalls: [], startedAt: 0 },
      isRunning: true,
    });
    expect(wsOnly.map((i) => i.type)).toEqual(["user", "activity"]);
    expect((wsOnly[1] as Extract<TimelineItem, { type: "activity" }>).entries).toHaveLength(0);
    expect((wsOnly[1] as Extract<TimelineItem, { type: "activity" }>).inProgress).toBe(true);

    const withText = buildTimeline({
      messages: base,
      streaming: { thinking: "", text: "\n\nHello", toolCalls: [], startedAt: 0 },
      isRunning: true,
    });
    expect(withText.map((i) => i.type)).toEqual(["user", "assistant"]);
  });

  it("keeps the trailing ActivityGroup spinning between ToolResult commit and next streaming delta", () => {
    const afterToolResult = [
      msg("u1", "User", [text("go")]),
      msg("a1", "Assistant", [toolCallBlock("c1", "bash", { command: "ls" })]),
      toolMsg("t1", result("c1", "ok")),
    ];

    // streaming was cleared to null when a1 committed, but isRunning is still true
    const betweenRounds = buildTimeline({
      messages: afterToolResult,
      streaming: null,
      isRunning: true,
    });
    const activeGroup = betweenRounds[1] as Extract<TimelineItem, { type: "activity" }>;
    expect(activeGroup.inProgress).toBe(true);
    expect(activeGroup.liveStatus).toBe("Working…");

    // Once the turn ends, spinner stops.
    const ended = buildTimeline({ messages: afterToolResult, streaming: null, isRunning: false });
    const doneGroup = ended[1] as Extract<TimelineItem, { type: "activity" }>;
    expect(doneGroup.inProgress).toBe(false);
    expect(doneGroup.liveStatus).toBeNull();

    // If committed assistant text follows the activity group, the earlier group is not spinning.
    const withTextAfter = buildTimeline({
      messages: [...afterToolResult, msg("a2", "Assistant", [text("Done")])],
      streaming: null,
      isRunning: true,
    });
    expect((withTextAfter[1] as Extract<TimelineItem, { type: "activity" }>).inProgress).toBe(false);
  });

  it("preserves referential identity of committed items across streaming deltas without mutating committed state", () => {
    const messages = [
      msg("u1", "User", [text("Turn 1")]),
      msg("a1", "Assistant", [thinking("hmm"), toolCallBlock("c1", "bash", { command: "ls" }), text("Answer 1")]),
      toolMsg("t1", result("c1", "ok")),
      msg("u2", "User", [text("Turn 2")]),
      msg("a2", "Assistant", [toolCallBlock("c2", "read", { path: "a.ts" })]),
      toolMsg("t2", result("c2", "contents")),
    ];
    const committed = buildCommittedTimeline(messages);

    // Idle returns committed.items directly.
    expect(applyLiveTimeline(committed, { streaming: null, isRunning: false })).toBe(committed.items);

    const delta1 = applyLiveTimeline(committed, {
      streaming: { thinking: "", text: "Hel", toolCalls: [], startedAt: 1 },
      isRunning: true,
    });
    const delta2 = applyLiveTimeline(committed, {
      streaming: { thinking: "", text: "Hello world", toolCalls: [], startedAt: 1 },
      isRunning: true,
    });
    const betweenToolRounds = applyLiveTimeline(committed, {
      streaming: null,
      isRunning: true,
    });

    // All historical items (Turn 1 + Turn 2 user + completed activity when followed by live text) keep exact references.
    for (let i = 0; i < committed.items.length; i++) {
      expect(delta1[i]).toBe(committed.items[i]);
      expect(delta2[i]).toBe(committed.items[i]);
    }
    // Between tool rounds clones only the trailing activity group; earlier items stay identical and committed is unmutated.
    for (let i = 0; i < committed.items.length - 1; i++) {
      expect(betweenToolRounds[i]).toBe(committed.items[i]);
    }
    expect((betweenToolRounds[committed.items.length - 1] as Extract<TimelineItem, { type: "activity" }>).inProgress).toBe(true);
    expect((committed.items[committed.items.length - 1] as Extract<TimelineItem, { type: "activity" }>).inProgress).toBe(false);
  });

  it("skips re-rendering historical TimelineItemView components across streaming deltas", () => {
    const messages = [
      msg("u1", "User", [text("Turn 1")]),
      msg("a1", "Assistant", [toolCallBlock("c1", "bash", { command: "ls" }), text("Historical answer")]),
      toolMsg("t1", result("c1", "ok")),
      msg("u2", "User", [text("Turn 2")]),
    ];
    const committed = buildCommittedTimeline(messages);
    const historicalActivity = committed.items[1] as Extract<TimelineItem, { type: "activity" }>;
    const historicalAssistant = committed.items[2] as Extract<TimelineItem, { type: "assistant" }>;
    const activityEntriesFilterSpy = vi.spyOn(historicalActivity.entries, "filter");
    const assistantBlocksMapSpy = vi.spyOn(historicalAssistant.blocks, "map");
    const onOpenLightbox = () => {};

    function TimelineHarness({ items }: { items: TimelineItem[] }) {
      return (
        <>
          {items.map((item) => (
            <TimelineItemView
              key={item.id}
              item={item}
              spaceId="sp-1"
              canFork
              onOpenLightbox={onOpenLightbox}
            />
          ))}
        </>
      );
    }

    const step1 = applyLiveTimeline(committed, {
      streaming: { thinking: "", text: "H", toolCalls: [], startedAt: 1 },
      isRunning: true,
    });
    const { rerender } = render(
      <RouterProvider>
        <TimelineHarness items={step1} />
      </RouterProvider>,
    );
    const initialActivityRenders = activityEntriesFilterSpy.mock.calls.length;
    const initialAssistantRenders = assistantBlocksMapSpy.mock.calls.length;
    expect(initialActivityRenders).toBeGreaterThan(0);
    expect(initialAssistantRenders).toBeGreaterThan(0);
    expect(screen.getByText("H")).toBeInTheDocument();

    const step2 = applyLiveTimeline(committed, {
      streaming: { thinking: "", text: "Hello", toolCalls: [], startedAt: 1 },
      isRunning: true,
    });
    rerender(
      <RouterProvider>
        <TimelineHarness items={step2} />
      </RouterProvider>,
    );
    // Historical items kept their object identity, so React.memo prevented re-renders.
    expect(activityEntriesFilterSpy.mock.calls.length).toBe(initialActivityRenders);
    expect(assistantBlocksMapSpy.mock.calls.length).toBe(initialAssistantRenders);
    // Live streaming tail updated.
    expect(screen.getByText("Hello")).toBeInTheDocument();
  });

  it("skips system messages without text and empty assistant messages", () => {
    const items = buildTimeline({
      messages: [msg("s1", "System", [text("  ")]), msg("s2", "System", [text("Compacted")]), msg("a1", "Assistant", [text("  ")])],
    });
    expect(items).toEqual([{ type: "system", id: "system-s2", text: "Compacted" }]);
  });

  it("compactPreview uses the last non-empty line", () => {
    expect(compactPreview("a\nlast line\n\n", 100)).toBe("last line");
    expect(compactPreview("abcdef", 3)).toBe("abc…");
  });
});

// ---- Components ----

describe("Session view has no owner name or avatar", () => {
  it("renders user and assistant messages without avatars or owner labels, keeping timestamp and actions", () => {
    const onFork = vi.fn();
    const user = msg("u1", "User", [text("Hello there")]);
    const { container } = renderWithRouter(
      <>
        <UserMessageItem message={user} canFork onForkFromMessage={onFork} onOpenLightbox={() => {}} />
        <AssistantTextItem
          item={{
            type: "assistant",
            id: "text-u1-0",
            message: msg("a1", "Assistant", [text("Hi!")], { usage: { inputTokens: 1500, outputTokens: 20 } as Message["usage"] }),
            blocks: [text("Hi!")],
            showMeta: true,
            streaming: false,
            pageIds: [],
          }}
          canFork
          onForkFromMessage={onFork}
          onOpenLightbox={() => {}}
        />
      </>,
    );
    expect(screen.queryByText("Assistant")).not.toBeInTheDocument();
    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelector(".lucide-user")).toBeNull();
    expect(container.querySelector(".lucide-sparkles")).toBeNull();

    const assistant = screen.getByTestId("assistant-message");
    expect(within(assistant).getByText(/1\.5k in/i)).toBeInTheDocument();
    fireEvent.click(within(assistant).getByRole("button", { name: "Fork session from this message" }));
    expect(onFork).toHaveBeenCalledWith("a1");
    expect(within(screen.getByTestId("user-message")).getByRole("button", { name: "Copy message" })).toBeInTheDocument();
  });

  it("hides the meta row for streaming text and fork for optimistic user messages", () => {
    renderWithRouter(
      <>
        <UserMessageItem message={msg("u1", "User", [text("x")])} isOptimistic canFork onForkFromMessage={() => {}} onOpenLightbox={() => {}} />
        <AssistantTextItem
          item={{ type: "assistant", id: "t", blocks: [text("partial")], showMeta: false, streaming: true, pageIds: [] }}
          onOpenLightbox={() => {}}
        />
      </>,
    );
    expect(screen.getByText("Sending…")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Fork session from this message" })).not.toBeInTheDocument();
    expect(screen.queryByTestId("assistant-meta")).not.toBeInTheDocument();
  });

  it("ChatView session transcript shows no 'Assistant' label or avatar and groups tool activity", async () => {
    window.localStorage.clear();
    if (typeof HTMLElement.prototype.scrollTo !== "function") HTMLElement.prototype.scrollTo = () => {};
    const session: Session = {
      id: "sess-1",
      spaceId: "sp-1",
      title: "Test Session",
      createdAt: T0,
      updatedAt: T0,
      providerId: "native",
      modelId: "m",
      target: { type: "Native", value: { providerId: "native", modelId: "m" } },
      messageCount: 4,
      isRunning: false,
    } as Session;
    const messages = [
      msg("e1", "User", [text(WAKEUP)]),
      msg("e2", "User", [text(DIGEST)]),
      msg("a1", "Assistant", [thinking("hmm"), toolCallBlock("c1", "bash", { command: "ls" })]),
      toolMsg("t1", result("c1", "ok")),
      msg("a2", "Assistant", [text("Final answer")]),
    ];
    const json = (data: unknown) => new Response(JSON.stringify(data), { headers: { "Content-Type": "application/json" } });
    const fetchImpl = vi.fn<typeof fetch>(async (input) => {
      const url = String(input);
      if (url.endsWith("/api/v1/auth/status")) return json({ authRequired: false, authenticated: true });
      if (url.endsWith("/api/v1/spaces")) return json({ spaces: [] });
      if (url.endsWith("/api/v1/bots")) return json({ bots: [] });
      if (url.endsWith("/api/v1/sessions")) return json({ sessions: [session] });
      if (url.includes("/api/v1/user-inbox")) return json({ openCount: 0, items: [] });
      if (url.endsWith("/api/v1/external-agents/probe")) return json({ runtimes: [] });
      if (url.includes("/api/v1/sessions/sess-1/view")) {
        return json({
          session,
          messages,
          hasMoreMessages: false,
          usage: null,
          activeSubagents: [],
          pendingMessages: [],
        });
      }
      return json({ ok: true });
    });
    const client = new HorsieApiClient({ baseUrl: "", fetchImpl });
    const stream = new HorsieEventStream({ url: "/api/v1/events" });
    vi.spyOn(stream, "start").mockImplementation(() => {});
    vi.spyOn(stream, "stop").mockImplementation(() => {});

    render(
      <RouterProvider>
        <AppStoreProvider client={client} stream={stream}>
          <ChatView mode="session" spaceId="sp-1" sessionId="sess-1" />
        </AppStoreProvider>
      </RouterProvider>,
    );

    expect(await screen.findByText("Final answer")).toBeInTheDocument();
    expect(screen.queryByText("Assistant")).not.toBeInTheDocument();
    expect(screen.getAllByTestId("activity-group")).toHaveLength(1);
    expect(screen.getByText("1 thought · 1 tool call (bash)")).toBeInTheDocument();
    expect(screen.getByTestId("event-group")).toHaveTextContent("2 events");
    expect(screen.queryByText(/\[Scheduled wake-up/)).not.toBeInTheDocument();
  });
});

describe("EventCard & EventGroup", () => {
  it("renders severity badges and expands/collapses details", () => {
    const event = parseEventNotification(DIGEST)!;
    renderWithRouter(<EventCard event={event} message={msg("e1", "User", [text(DIGEST)])} />);
    const badgeEls = screen.getAllByTestId("severity-badge");
    const badges = badgeEls.map((b) => b.textContent);
    expect(badges).toEqual(["URGENT", "INFO", "LOW"]);
    expect(badgeEls[0]).toHaveStyle({ color: "var(--priority-urgent-text)" });
    expect(screen.getByText("session failed")).toBeInTheDocument();
    expect(screen.getByText("#42 → review: Fix login")).toBeInTheDocument();
    expect(screen.queryByTestId("event-details")).not.toBeInTheDocument();

    const toggle = screen.getByRole("button", { name: /details/i });
    fireEvent.click(toggle);
    expect(screen.getByTestId("event-details")).toHaveTextContent("The deploy failed with exit code 1.");
    expect(screen.getByRole("button", { name: /hide/i })).toHaveAttribute("aria-expanded", "true");
    fireEvent.click(screen.getByRole("button", { name: /hide/i }));
    expect(screen.queryByTestId("event-details")).not.toBeInTheDocument();
  });

  it("previews long bodies with a show-all control", () => {
    const longBody = Array.from({ length: 20 }, (_, i) => `Line number ${i + 1}`).join("\n\n");
    const raw = `[Scheduled wake-up: Nightly]\n${longBody}`;
    renderWithRouter(<EventCard event={parseEventNotification(raw)!} message={msg("e1", "User", [text(raw)])} />);
    fireEvent.click(screen.getByRole("button", { name: /details/i }));
    expect(screen.queryByText("Line number 20")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /show all/i }));
    expect(screen.getByText("Line number 20")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /show less/i }));
    expect(screen.queryByText("Line number 20")).not.toBeInTheDocument();
  });

  it("omits the details toggle when the body is empty and shows a queued marker", () => {
    const raw = "[Scheduled wake-up: Ping (s1)]";
    renderWithRouter(<EventCard event={parseEventNotification(raw)!} message={msg("e1", "User", [text(raw)])} pending />);
    expect(screen.queryByRole("button", { name: /details/i })).not.toBeInTheDocument();
    expect(screen.getByLabelText("Queued")).toBeInTheDocument();
    expect(screen.getByText("Ping")).toBeInTheDocument();
  });

  it("collapses back-to-back events into a header with count + latest summary", () => {
    const events = [
      { message: msg("e1", "User", [text(DIGEST)]), event: parseEventNotification(DIGEST)!, optimistic: false },
      { message: msg("e2", "User", [text(WAKEUP)]), event: parseEventNotification(WAKEUP)!, optimistic: false },
    ];
    renderWithRouter(<EventGroup events={events} />);
    const header = screen.getByRole("button", { name: /2 events/ });
    expect(header).toHaveAttribute("aria-expanded", "false");
    expect(header).toHaveTextContent("latest:");
    expect(header).toHaveTextContent("Backlog Watcher");
    expect(within(header).getByTestId("severity-badge")).toHaveTextContent("URGENT");
    expect(screen.queryAllByTestId("event-card")).toHaveLength(0);

    fireEvent.click(header);
    expect(screen.getAllByTestId("event-card")).toHaveLength(2);
    fireEvent.click(header);
    expect(screen.queryAllByTestId("event-card")).toHaveLength(0);
  });

  it("renders a single event without a group header", () => {
    renderWithRouter(
      <EventGroup events={[{ message: msg("e1", "User", [text(WAKEUP)]), event: parseEventNotification(WAKEUP)!, optimistic: false }]} />,
    );
    expect(screen.queryByTestId("event-group")).not.toBeInTheDocument();
    expect(screen.getByTestId("event-card")).toHaveAttribute("data-kind", "ScheduledWakeup");
  });
});

describe("ActivityGroup", () => {
  const entries: ActivityEntry[] = [
    { kind: "thought", id: "th", text: "Let me look", streaming: false },
    { kind: "tool", id: "c1", call: call("c1", "bash", { command: "ls" }), result: result("c1", "ok"), running: false },
    { kind: "tool", id: "c2", call: call("c2", "read", { path: "x" }), result: result("c2", "nope", true, "read"), running: false },
  ];

  it("is collapsed by default with a summary + error badge and expands to the individual blocks", () => {
    renderWithRouter(<ActivityGroup entries={entries} inProgress={false} liveStatus={null} pageCards={[]} />);
    const header = screen.getByRole("button", { name: /1 thought · 2 tool calls/ });
    expect(header).toHaveAttribute("aria-expanded", "false");
    expect(screen.getByLabelText("1 failed")).toBeInTheDocument();
    expect(screen.queryByTestId("activity-entries")).not.toBeInTheDocument();

    fireEvent.click(header);
    const list = screen.getByTestId("activity-entries");
    expect(within(list).getByText("Thought process")).toBeInTheDocument();
    expect(within(list).getAllByText(/bash|read/).length).toBeGreaterThanOrEqual(2);
    fireEvent.click(header);
    expect(screen.queryByTestId("activity-entries")).not.toBeInTheDocument();
  });

  it("shows a spinner and live status while in progress, and page cards below the group", () => {
    renderWithRouter(
      <ActivityGroup
        entries={entries.slice(0, 1)}
        inProgress
        liveStatus="bash: sleep 5"
        pageCards={[{ pageId: "pg-1", title: "Weekly report" }]}
      />,
    );
    expect(screen.getByLabelText("In progress")).toBeInTheDocument();
    expect(screen.getByTestId("activity-live-status")).toHaveTextContent("bash: sleep 5");
    const group = screen.getByTestId("activity-group");
    const card = screen.getByText("Weekly report");
    // The page card sits after (outside) the collapsible box.
    expect(group.firstElementChild?.contains(card)).toBe(false);
  });

  it("renders an empty in-progress group as a non-expandable Working… row", () => {
    renderWithRouter(<ActivityGroup entries={[]} inProgress liveStatus="Working…" pageCards={[]} />);
    const btn = screen.getByRole("button", { name: /working…/i });
    expect(btn).toBeDisabled();
    fireEvent.click(btn);
    expect(screen.queryByTestId("activity-entries")).not.toBeInTheDocument();
  });

  it("keeps the same group (and its expanded state) when the live turn commits", async () => {
    const base = [
      msg("u1", "User", [text("go")]),
      msg("a1", "Assistant", [toolCallBlock("c1", "bash", { command: "ls" })]),
      toolMsg("t1", result("c1", "ok")),
    ];
    const live = buildTimeline({
      messages: base,
      streaming: { thinking: "Thinking hard", text: "", toolCalls: [], startedAt: 0 },
      isRunning: true,
    });
    const { rerender } = render(renderTimeline(live));
    const groupBefore = screen.getByTestId("activity-group");
    expect(groupBefore).toHaveAttribute("data-in-progress", "true");
    fireEvent.click(within(groupBefore).getAllByRole("button")[0]);
    expect(screen.getByTestId("activity-entries")).toBeInTheDocument();

    const committed = buildTimeline({
      messages: [...base, msg("a2", "Assistant", [thinking("Thinking hard"), text("Done")])],
    });
    rerender(renderTimeline(committed));
    await waitFor(() => expect(screen.getByText("Done")).toBeInTheDocument());
    const groupAfter = screen.getByTestId("activity-group");
    expect(groupAfter).toBe(groupBefore);
    expect(groupAfter).toHaveAttribute("data-in-progress", "false");
    expect(screen.getByTestId("activity-entries")).toBeInTheDocument();
  });
});
