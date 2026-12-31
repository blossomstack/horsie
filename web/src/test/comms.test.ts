import { describe, expect, it } from "vitest";
import type { Bot, Space } from "../api";
import { sanitizeHeaderFilename, type CommsFeedItem } from "../api/comms";
import {
  applyLiveFeedItem,
  bodyNeedsClamp,
  buildAmbiguityTargetChips,
  buildMentionCandidates,
  clampBodyPreview,
  detectMentionTrigger,
  filterMentionCandidates,
  insertMention,
  isAutoRoutedItem,
  isSystemNoticeItem,
  prependCommsTarget,
  replaceFeedItems,
  shouldShowRecipient,
} from "../features/comms/commsUtils";

function sampleSpace(id: string, name: string, isRoot = false): Space {
  return {
    id,
    name,
    createdAt: "2026-12-30T00:00:00Z",
    computerControlEnabled: false,
    computerControlAllowedApps: [],
    workspaceDir: `/tmp/${id}`,
    isRoot,
  };
}

function sampleFeedItem(overrides: Partial<CommsFeedItem> = {}): CommsFeedItem {
  return {
    id: "item-1",
    sourceKind: "maintainer_to_user",
    createdAt: "2026-12-30T10:00:00Z",
    senderType: "bot",
    senderName: "Engineering",
    recipientAlias: "@You",
    body: "Hello from Engineering",
    ...overrides,
  };
}

describe("commsUtils — @mention trigger, filter, and insert", () => {
  const spaces = [
    sampleSpace("root", "Horsie", true),
    sampleSpace("sp-eng", "Engineering"),
    sampleSpace("sp-mkt", "Marketing"),
    sampleSpace("sp-eng-ops", "EngOps"),
  ];
  const botsBySpace: Record<string, Bot> = {};

  it("builds @all, @Horsie, and user spaces in order", () => {
    const pool = buildMentionCandidates(spaces, botsBySpace);
    expect(pool.map((c) => c.alias)).toEqual(["all", "Horsie", "Engineering", "Marketing", "EngOps"]);
  });

  it("detects @mention triggers at start, after whitespace, and in chained mentions", () => {
    expect(detectMentionTrigger("@en", 3)).toEqual({ start: 0, end: 3, query: "en" });
    expect(detectMentionTrigger("hey @Mar", 8)).toEqual({ start: 4, end: 8, query: "Mar" });
    expect(detectMentionTrigger("@Engineering @a", 15)).toEqual({
      start: 13,
      end: 15,
      query: "a",
    });
  });

  it("ignores mid-word @ such as emails and completed tokens followed by space", () => {
    expect(detectMentionTrigger("user@example.com", 16)).toBeNull();
    expect(detectMentionTrigger("@Engineering hello", 18)).toBeNull();
  });

  it("ranks exact alias > alias prefix > label prefix > substring", () => {
    const pool = buildMentionCandidates(spaces, botsBySpace);
    const matches = filterMentionCandidates(pool, "eng");
    expect(matches.map((c) => c.alias)).toEqual(["Engineering", "EngOps"]);

    const exactAll = filterMentionCandidates(pool, "all");
    expect(exactAll[0].alias).toBe("all");
  });

  it("inserts mention replacing the active trigger range and advances cursor", () => {
    const text = "Please check @eng right now";
    const trigger = detectMentionTrigger(text, 17);
    expect(trigger).not.toBeNull();
    const res = insertMention(text, trigger!, "Engineering");
    expect(res.text).toBe("Please check @Engineering  right now");
    expect(res.cursor).toBe("Please check @Engineering ".length);
  });
});

describe("commsUtils — shouldShowRecipient & clamping", () => {
  it("omits redundant → @You on non-user bubbles and empty recipients", () => {
    expect(shouldShowRecipient(sampleFeedItem({ senderType: "bot", recipientAlias: "@You" }))).toBe(
      false,
    );
    expect(shouldShowRecipient(sampleFeedItem({ senderType: "bot", recipientAlias: "you" }))).toBe(
      false,
    );
    expect(shouldShowRecipient(sampleFeedItem({ senderType: "user", recipientAlias: "   " }))).toBe(
      false,
    );
  });

  it("keeps agent→agent recipients", () => {
    expect(
      shouldShowRecipient(sampleFeedItem({ senderType: "bot", recipientAlias: "@Marketing" })),
    ).toBe(true);
  });

  it("hides the user's own target unless Horsie auto-routed it", () => {
    expect(
      shouldShowRecipient(sampleFeedItem({ senderType: "user", recipientAlias: "@Engineering" })),
    ).toBe(false);
    expect(
      shouldShowRecipient(
        sampleFeedItem({ senderType: "user", recipientAlias: "@Engineering", routedBy: "auto" }),
      ),
    ).toBe(true);
  });

  it("clamps long multi-line and long-character bodies cleanly", () => {
    const short = "Line 1\nLine 2";
    expect(bodyNeedsClamp(short)).toBe(false);
    expect(clampBodyPreview(short)).toBe(short);

    const manyLines = "1\n2\n3\n4\n5\n6\n7";
    expect(bodyNeedsClamp(manyLines)).toBe(true);
    expect(clampBodyPreview(manyLines)).toBe("1\n2\n3\n4\n5…");

    const longChars = "a".repeat(400);
    expect(bodyNeedsClamp(longChars)).toBe(true);
    const clamped = clampBodyPreview(longChars);
    expect(clamped.endsWith("…")).toBe(true);
    expect(clamped.length).toBeLessThanOrEqual(321);
  });

  it("detects system notices and auto-routed items", () => {
    expect(isSystemNoticeItem(sampleFeedItem({ senderType: "system" }))).toBe(true);
    expect(isSystemNoticeItem(sampleFeedItem({ sourceKind: "compaction" }))).toBe(true);
    expect(isSystemNoticeItem(sampleFeedItem({ senderType: "bot" }))).toBe(false);
    expect(isAutoRoutedItem(sampleFeedItem({ routedBy: "auto" }))).toBe(true);
    expect(isAutoRoutedItem(sampleFeedItem({ routedBy: undefined }))).toBe(false);
  });
});

describe("commsUtils — feed state, ambiguity chips & filename sanitization", () => {
  it("reverses newest-first feed into chronological order and deduplicates", () => {
    const newest = sampleFeedItem({ id: "b", createdAt: "2026-12-30T10:05:00Z" });
    const oldest = sampleFeedItem({ id: "a", createdAt: "2026-12-30T10:00:00Z" });
    const result = replaceFeedItems([newest, oldest, newest]);
    expect(result.map((i) => i.id)).toEqual(["a", "b"]);
  });

  it("applies live items respecting space/thread filters and deduplication", () => {
    const base = [sampleFeedItem({ id: "a", senderSpaceId: "sp-eng", threadId: "t-1" })];
    // Duplicate ignored
    expect(applyLiveFeedItem(base, base[0], "sp-eng", "t-1")).toBe(base);
    // Non-matching space ignored
    const otherSpace = sampleFeedItem({ id: "b", senderSpaceId: "sp-mkt", threadId: "t-1" });
    expect(applyLiveFeedItem(base, otherSpace, "sp-eng", "t-1")).toBe(base);
    // Matching item appended
    const matching = sampleFeedItem({ id: "c", recipientSpaceId: "sp-eng", threadId: "t-1" });
    expect(applyLiveFeedItem(base, matching, "sp-eng", "t-1").map((i) => i.id)).toEqual(["a", "c"]);
    // @all broadcast passes active space filter (matching server SSE behavior)
    const broadcast = sampleFeedItem({
      id: "d",
      senderSpaceId: "sp-mkt",
      recipientSpaceId: undefined,
      recipientAlias: "@all",
      threadId: "t-1",
    });
    expect(applyLiveFeedItem(base, broadcast, "sp-eng", "t-1").map((i) => i.id)).toEqual([
      "a",
      "d",
    ]);
    // @all broadcast still respects active thread filter
    const wrongThreadBroadcast = sampleFeedItem({
      id: "e",
      senderSpaceId: "sp-mkt",
      recipientAlias: "@all",
      threadId: "t-other",
    });
    expect(applyLiveFeedItem(base, wrongThreadBroadcast, "sp-eng", "t-1")).toBe(base);
  });

  it("deduplicates ambiguity chips and prepends target cleanly", () => {
    expect(buildAmbiguityTargetChips(["@Engineering", "horsie", "Marketing"])).toEqual([
      "Engineering",
      "horsie",
      "Marketing",
      "all",
    ]);
    expect(prependCommsTarget("check the deploy", "Engineering")).toBe(
      "@Engineering check the deploy",
    );
  });

  it("sanitizes non-ASCII attachment filenames for HTTP headers", () => {
    expect(sanitizeHeaderFilename("report 2026.pdf")).toBe("report 2026.pdf");
    expect(sanitizeHeaderFilename("截屏\r\n.png")).toBe("__.png");
  });
});
