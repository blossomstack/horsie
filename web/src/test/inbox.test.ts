import { describe, expect, it } from "vitest";
import type { Space, UserInboxItem } from "../api";
import {
  applyNoteSubmissionResult,
  countItemsForTab,
  filterAndSortInboxItems,
  formatApprovalArgsPreview,
  formatRemainingCountdown,
  linkButtonLabel,
  parseInboxDeepLink,
  upsertInboxItem,
} from "../features/inbox/inboxUtils";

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

function sampleInboxItem(overrides: Partial<UserInboxItem> = {}): UserInboxItem {
  return {
    id: "inb-1",
    spaceId: "sp-dev",
    spaceName: "HorsieDev",
    title: "Approve release",
    summary: "Ready to ship",
    kind: "Approval",
    urgency: "Normal",
    status: "Open",
    createdAt: "2026-12-30T10:00:00Z",
    updatedAt: "2026-12-30T10:00:00Z",
    ...overrides,
  };
}

describe("inboxUtils — filtering, sorting & state transitions", () => {
  const items: UserInboxItem[] = [
    sampleInboxItem({
      id: "low",
      spaceId: "sp-a",
      urgency: "Low",
      status: "Open",
      createdAt: "2026-12-30T12:00:00Z",
    }),
    sampleInboxItem({
      id: "urgent",
      spaceId: "sp-b",
      urgency: "Urgent",
      status: "Open",
      createdAt: "2026-12-30T09:00:00Z",
    }),
    sampleInboxItem({
      id: "high",
      spaceId: "sp-a",
      urgency: "High",
      status: "Open",
      createdAt: "2026-12-30T11:00:00Z",
    }),
    sampleInboxItem({
      id: "done-older",
      spaceId: "sp-a",
      urgency: "Normal",
      status: "Done",
      resolvedAt: "2026-12-30T08:00:00Z",
    }),
    sampleInboxItem({
      id: "dismissed-newer",
      spaceId: "sp-b",
      urgency: "Normal",
      status: "Dismissed",
      resolvedAt: "2026-12-30T13:00:00Z",
    }),
  ];

  it("sorts Open tab by urgency descending then createdAt descending", () => {
    const open = filterAndSortInboxItems(items, "open");
    expect(open.map((i) => i.id)).toEqual(["urgent", "high", "low"]);
  });

  it("sorts Done tab by resolvedAt/updatedAt descending", () => {
    const done = filterAndSortInboxItems(items, "done");
    expect(done.map((i) => i.id)).toEqual(["dismissed-newer", "done-older"]);
  });

  it("places Open items ahead of Done/Dismissed items in All tab", () => {
    const all = filterAndSortInboxItems(items, "all");
    expect(all.map((i) => i.id)).toEqual([
      "urgent",
      "high",
      "low",
      "dismissed-newer",
      "done-older",
    ]);
  });

  it("filters by spaceId and computes accurate tab counts", () => {
    expect(countItemsForTab(items, "open", "sp-a")).toBe(2);
    expect(countItemsForTab(items, "done", "sp-a")).toBe(1);
    expect(countItemsForTab(items, "all", "sp-a")).toBe(3);
  });

  it("upserts updated items in place (resolve / reopen transitions)", () => {
    const resolved = { ...items[0], status: "Done" as const, resolutionNote: "Shipped" };
    const updated = upsertInboxItem(items, resolved);
    expect(updated.find((i) => i.id === "low")?.status).toBe("Done");
    expect(updated.find((i) => i.id === "low")?.resolutionNote).toBe("Shipped");
  });

  it("preserves noteDraft on failed resolve and clears it on success", () => {
    const drafts = { "inb-1": "Please use staging first", "inb-2": "Keep me" };
    const afterFailure = applyNoteSubmissionResult(drafts, "inb-1", false);
    expect(afterFailure).toBe(drafts);
    expect(afterFailure["inb-1"]).toBe("Please use staging first");

    const afterSuccess = applyNoteSubmissionResult(drafts, "inb-1", true);
    expect(afterSuccess["inb-1"]).toBeUndefined();
    expect(afterSuccess["inb-2"]).toBe("Keep me");
  });
});

describe("inboxUtils — deep link parsing & formatting", () => {
  const spaces = [
    sampleSpace("root", "Horsie", true),
    sampleSpace("sp-dev", "HorsieDev"),
    sampleSpace("sp-ops", "Ops"),
  ];

  it("parses horsie:// and legacy ti:// page, issue, session, and space deep links", () => {
    expect(parseInboxDeepLink("horsie://page/pg-42", spaces, "sp-dev")).toEqual({
      type: "route",
      route: { kind: "page", pageId: "pg-42", spaceId: "sp-dev" },
    });

    expect(parseInboxDeepLink("horsie://issue/HorsieDev/204", spaces)).toEqual({
      type: "route",
      route: { kind: "issues", spaceId: "sp-dev", issueId: "204" },
    });

    expect(parseInboxDeepLink("ti://session/sess-99", spaces, "sp-ops")).toEqual({
      type: "route",
      route: { kind: "session", spaceId: "sp-ops", sessionId: "sess-99" },
    });

    expect(parseInboxDeepLink("horsie://space/Horsie", spaces)).toEqual({
      type: "route",
      route: { kind: "horsie" },
    });

    expect(parseInboxDeepLink("https://example.com/pr/1", spaces)).toEqual({
      type: "external",
      url: "https://example.com/pr/1",
    });
  });

  it("returns crisp link button labels", () => {
    expect(linkButtonLabel("horsie://page/p1")).toBe("Open Page");
    expect(linkButtonLabel("horsie://issue/HorsieDev/204")).toBe("Open Issue");
    expect(linkButtonLabel("ti://session/s1")).toBe("Open Chat");
    expect(linkButtonLabel("https://example.com")).toBe("Open Link");
  });

  it("formats approval countdowns and bash/JSON argument previews", () => {
    const now = Date.parse("2026-12-30T10:00:00Z");
    expect(formatRemainingCountdown("2026-12-30T10:08:42Z", now)).toBe("8m 42s left");
    expect(formatRemainingCountdown("2026-12-30T10:00:30Z", now)).toBe("30s left");
    expect(formatRemainingCountdown("2026-12-30T09:59:59Z", now)).toBe("Timed out");

    expect(formatApprovalArgsPreview("bash", { command: "git status" })).toBe("$ git status");
    expect(formatApprovalArgsPreview("write", { path: "a.ts" })).toContain('"path": "a.ts"');
  });
});
