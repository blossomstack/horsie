import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { HorsieApiClient, HorsieEventStream, type SseListener, type SseStreamEvent } from "../api";
import type { BoardIssueItem, Issue, IssueComment, IssueLabel } from "../api/issues";
import { KanbanBoardView } from "../features/kanban";
import {
  appendUniqueComment,
  applyOptimisticMove,
  applySseIssueDeleted,
  applySseIssueUpdated,
  compareIssuesForSort,
  filterBoardItems,
  groupByColumn,
  LANE_SORT_STORAGE_KEY,
  loadLaneSorts,
  saveLaneSorts,
} from "../features/kanban/boardLogic";
import { MarkdownRenderer } from "../features/kanban/MarkdownRenderer";
import { AppStoreProvider, RouterProvider, useRouter } from "../state";

const LABEL_UI: IssueLabel = {
  id: "lbl-ui",
  spaceId: "sp-dev",
  name: "ui",
  color: "#c25ab8",
  description: "",
  createdAt: "2026-01-01T00:00:00Z",
};

const LABEL_BUG: IssueLabel = {
  id: "lbl-bug",
  spaceId: "sp-dev",
  name: "bug",
  color: "#d73a4a",
  description: "",
  createdAt: "2026-01-01T00:00:00Z",
};

const LABEL_PERF: IssueLabel = {
  id: "lbl-perf",
  spaceId: "sp-dev",
  name: "perf",
  color: "#1d76db",
  description: "",
  createdAt: "2026-01-01T00:00:00Z",
};

function makeIssue(overrides: Partial<Issue> & { id: string; number: number; title: string }): Issue {
  return {
    spaceId: "sp-dev",
    description: "",
    status: "Todo",
    position: 0,
    imagePaths: [],
    createdAt: "2026-01-01T00:00:00Z",
    updatedAt: "2026-01-01T00:00:00Z",
    labels: [],
    ...overrides,
  };
}

function makeItem(
  overrides: Partial<Issue> & { id: string; number: number; title: string },
  counts?: { commentCount?: number; linkCount?: number },
): BoardIssueItem {
  return {
    issue: makeIssue(overrides),
    commentCount: counts?.commentCount ?? 0,
    linkCount: counts?.linkCount ?? 0,
  };
}

describe("boardLogic: filtering", () => {
  const items: BoardIssueItem[] = [
    makeItem({
      id: "i-1",
      number: 101,
      title: "Fix drag indicator flicker",
      description: "Smooth drop indicator on Safari",
      status: "Todo",
      position: 0,
      labels: [LABEL_UI, LABEL_BUG],
    }),
    makeItem({
      id: "i-2",
      number: 102,
      title: "Optimize board query",
      description: "Reduce SQLite round trips",
      status: "InProgress",
      position: 0,
      labels: [LABEL_PERF],
    }),
    makeItem({
      id: "i-3",
      number: 103,
      title: "Polish dark mode cards",
      description: "Check contrast for yellow pills",
      status: "Review",
      position: 0,
      labels: [LABEL_UI],
    }),
  ];

  it("filters by text query across title, description, #number, and labels", () => {
    expect(
      filterBoardItems(items, { q: "flicker", labels: [], labelMatch: "any" }).map(
        (i) => i.issue.id,
      ),
    ).toEqual(["i-1"]);

    expect(
      filterBoardItems(items, { q: "sqlite", labels: [], labelMatch: "any" }).map(
        (i) => i.issue.id,
      ),
    ).toEqual(["i-2"]);

    expect(
      filterBoardItems(items, { q: "#103", labels: [], labelMatch: "any" }).map((i) => i.issue.id),
    ).toEqual(["i-3"]);

    expect(
      filterBoardItems(items, { q: "102", labels: [], labelMatch: "any" }).map((i) => i.issue.id),
    ).toEqual(["i-2"]);
  });

  it("filters by multi-label with 'any' vs 'all' match modes (case-insensitive)", () => {
    const anyRes = filterBoardItems(items, {
      q: "",
      labels: ["UI", "perf"],
      labelMatch: "any",
    });
    expect(anyRes.map((i) => i.issue.id)).toEqual(["i-1", "i-2", "i-3"]);

    const allRes = filterBoardItems(items, {
      q: "",
      labels: ["UI", "bug"],
      labelMatch: "all",
    });
    expect(allRes.map((i) => i.issue.id)).toEqual(["i-1"]);

    const impossibleAll = filterBoardItems(items, {
      q: "",
      labels: ["ui", "perf"],
      labelMatch: "all",
    });
    expect(impossibleAll).toEqual([]);
  });
});

describe("boardLogic: optimistic move, reorder & SSE reconciliation", () => {
  const baseItems: BoardIssueItem[] = [
    makeItem({ id: "t-1", number: 1, title: "First todo", status: "Todo", position: 0 }),
    makeItem({ id: "t-2", number: 2, title: "Second todo", status: "Todo", position: 1 }),
    makeItem({ id: "t-3", number: 3, title: "Third todo", status: "Todo", position: 2 }),
    makeItem({ id: "p-1", number: 4, title: "WIP task", status: "InProgress", position: 0 }),
  ];

  it("moves an issue across columns and normalizes positions in both columns", () => {
    const res = applyOptimisticMove(baseItems, "t-1", "InProgress", 0);
    expect(res.changed).toBe(true);
    expect(res.sameColumn).toBe(false);
    expect(res.targetStatus).toBe("InProgress");
    expect(res.targetPosition).toBe(0);

    const grouped = groupByColumn(res.nextItems);
    expect(grouped.Todo.map((i) => [i.issue.id, i.issue.position])).toEqual([
      ["t-2", 0],
      ["t-3", 1],
    ]);
    expect(grouped.InProgress.map((i) => [i.issue.id, i.issue.position])).toEqual([
      ["t-1", 0],
      ["p-1", 1],
    ]);
    // previousItems remains intact for rollback
    expect(groupByColumn(res.previousItems).Todo.map((i) => i.issue.id)).toEqual([
      "t-1",
      "t-2",
      "t-3",
    ]);
  });

  it("reorders vertically within the same column", () => {
    const movedDown = applyOptimisticMove(baseItems, "t-1", "Todo", 2);
    expect(movedDown.changed).toBe(true);
    expect(movedDown.sameColumn).toBe(true);
    expect(movedDown.targetPosition).toBe(2);
    expect(groupByColumn(movedDown.nextItems).Todo.map((i) => [i.issue.id, i.issue.position])).toEqual([
      ["t-2", 0],
      ["t-3", 1],
      ["t-1", 2],
    ]);

    const noOp = applyOptimisticMove(baseItems, "t-2", "Todo", 1);
    expect(noOp.changed).toBe(false);
  });

  it("reconciles SSE IssueUpdated and IssueDeleted while preserving comment counts", () => {
    const seeded = [makeItem({ id: "t-1", number: 1, title: "Old title" }, { commentCount: 4 })];
    const updated = applySseIssueUpdated(
      seeded,
      makeIssue({ id: "t-1", number: 1, title: "New title", status: "Review" }),
    );
    expect(updated).toHaveLength(1);
    expect(updated[0].issue.title).toBe("New title");
    expect(updated[0].issue.status).toBe("Review");
    expect(updated[0].commentCount).toBe(4);

    const afterDelete = applySseIssueDeleted(updated, "t-1");
    expect(afterDelete).toHaveLength(0);
  });

  it("deduplicates comments by id via appendUniqueComment", () => {
    const existing: IssueComment[] = [
      {
        id: "c-1",
        issueId: "iss-1",
        authorType: "user",
        authorName: "User",
        body: "First",
        createdAt: "2026-01-01T00:00:00Z",
      },
    ];
    const dup = appendUniqueComment(existing, { ...existing[0] });
    expect(dup).toHaveLength(1);

    const added = appendUniqueComment(existing, {
      id: "c-2",
      issueId: "iss-1",
      authorType: "user",
      authorName: "User",
      body: "Second",
      createdAt: "2026-01-02T00:00:00Z",
    });
    expect(added.map((c) => c.id)).toEqual(["c-1", "c-2"]);
  });
});

describe("MarkdownRenderer: underscore emphasis", () => {
  it("does not italicize snake_case_identifiers while keeping standalone _italic_ and __bold__", () => {
    const { container } = render(
      <MarkdownRenderer content="Use snake_case_identifiers and foo__bar__baz with _italic_ and __bold__." />,
    );
    expect(container.textContent).toContain("snake_case_identifiers");
    expect(container.textContent).toContain("foo__bar__baz");
    const ems = Array.from(container.querySelectorAll("em")).map((el) => el.textContent);
    expect(ems).toEqual(["italic"]);
    const strongs = Array.from(container.querySelectorAll("strong")).map((el) => el.textContent);
    expect(strongs).toEqual(["bold"]);
  });
});

class TestEventStream extends HorsieEventStream {
  private testListeners = new Set<SseListener>();

  override subscribe(listener: SseListener): () => void {
    this.testListeners.add(listener);
    const unsub = super.subscribe(listener);
    return () => {
      this.testListeners.delete(listener);
      unsub();
    };
  }

  push(msg: SseStreamEvent): void {
    for (const listener of this.testListeners) {
      listener(msg);
    }
  }
}

interface MockBoardOptions {
  hasBot?: boolean;
  failMove?: boolean;
  failComment?: boolean;
  failPatch?: boolean;
  initialIssues?: Issue[];
  onCommentPost?: (comment: IssueComment) => Promise<void>;
}

function createBoardMockFetch(options: MockBoardOptions = {}) {
  const {
    hasBot = true,
    failMove = false,
    failComment = false,
    failPatch = false,
    initialIssues,
    onCommentPost,
  } = options;
  let nextNum = 3;
  const issues: Issue[] = initialIssues
    ? initialIssues.map((iss) => ({ ...iss }))
    : [
        makeIssue({
          id: "iss-1",
          number: 1,
          title: "Build Kanban board",
          description: "Initial **markdown** description",
          status: "Todo",
          position: 0,
          labels: [LABEL_UI],
        }),
        makeIssue({
          id: "iss-2",
          number: 2,
          title: "Add keyboard shortcuts",
          description: "",
          status: "InProgress",
          position: 0,
          labels: [LABEL_BUG],
        }),
      ];
  const moveCalls: Array<{ id: string; status: Issue["status"]; position?: number }> = [];
  const reorderCalls: Array<{ id: string; position: number }> = [];
  const commentsByIssue: Record<string, IssueComment[]> = {
    "iss-1": [
      {
        id: "c-1",
        issueId: "iss-1",
        authorType: "bot",
        authorName: "Dev Maintainer",
        body: "Looking into this now.",
        createdAt: "2026-01-02T00:00:00Z",
      },
    ],
  };

  const sentMessages: Array<{ sessionId: string; text: string }> = [];

  const fetchMock = vi.fn<typeof fetch>(async (input, init) => {
    const url = String(input);
    const method = (init?.method ?? "GET").toUpperCase();
    const json = (data: unknown, status = 200) =>
      new Response(JSON.stringify(data), {
        status,
        headers: { "Content-Type": "application/json" },
      });

    if (url.endsWith("/api/v1/auth/status")) {
      return json({ authRequired: false, authenticated: true });
    }
    if (url.endsWith("/api/v1/spaces")) {
      return json({
        spaces: [
          {
            id: "sp-dev",
            name: "HorsieDev",
            createdAt: "2026-01-01T00:00:00Z",
            computerControlEnabled: false,
            computerControlAllowedApps: [],
            workspaceDir: "/tmp/dev",
            isRoot: false,
          },
        ],
      });
    }
    if (url.endsWith("/api/v1/bots")) {
      return json({
        bots: hasBot
          ? [
              {
                id: "bot-dev",
                spaceId: "sp-dev",
                sessionId: "sess-bot-dev",
                name: "Dev Maintainer",
                icon: "🧭",
                thinkingLevel: "Medium",
                botDir: "/tmp/bot",
                autoCompactThreshold: 0,
                paused: false,
                workingHours: { enabled: false, startAt: "09:00", endAt: "18:00", days: [] },
                createdAt: "2026-01-01T00:00:00Z",
                updatedAt: "2026-01-01T00:00:00Z",
                isRunning: false,
              },
            ]
          : [],
      });
    }
    if (url.endsWith("/api/v1/sessions")) {
      return json({ sessions: [] });
    }
    if (url.includes("/api/v1/user-inbox")) {
      return json({ openCount: 0, items: [] });
    }
    if (url.includes("/api/v1/spaces/sp-dev/view")) {
      return json({
        spaces: [
          {
            id: "sp-dev",
            name: "HorsieDev",
            createdAt: "2026-01-01T00:00:00Z",
            computerControlEnabled: false,
            computerControlAllowedApps: [],
            workspaceDir: "/tmp/dev",
            isRoot: false,
          },
        ],
        activeSpaceId: "sp-dev",
        sessions: [],
        bots: [],
        openIssueCount: issues.length,
        settings: {},
        providers: [],
        spaceIssueNumbers: [],
        spaceMemoryDir: "/tmp/mem",
        spacePluginsDir: "/tmp/plug",
      });
    }
    if (url.includes("/api/v1/spaces/sp-dev/board")) {
      return json({
        spaceId: "sp-dev",
        issues: issues.map((issue) => ({
          issue,
          commentCount: (commentsByIssue[issue.id] ?? []).length,
          linkCount: 0,
        })),
        labels: [LABEL_UI, LABEL_BUG, LABEL_PERF],
      });
    }
    if (url.endsWith("/api/v1/spaces/sp-dev/issues") && method === "POST") {
      const body = JSON.parse(String(init?.body ?? "{}")) as { title: string; status?: Issue["status"] };
      const created = makeIssue({
        id: `iss-${nextNum}`,
        number: nextNum++,
        title: body.title,
        status: body.status ?? "Todo",
        position: issues.filter((i) => i.status === (body.status ?? "Todo")).length,
      });
      issues.push(created);
      return json(created, 201);
    }
    if (url.includes("/move") && method === "POST") {
      if (failMove) {
        return json({ code: "internal", message: "Simulated server failure" }, 500);
      }
      const id = url.split("/issues/")[1].split("/move")[0];
      const body = JSON.parse(String(init?.body ?? "{}")) as { status: Issue["status"]; position?: number };
      moveCalls.push({ id, status: body.status, position: body.position });
      const found = issues.find((i) => i.id === id);
      if (found) {
        found.status = body.status;
        if (body.position !== undefined) found.position = body.position;
        return json({ ...found });
      }
      return json({ code: "not_found", message: "not found" }, 404);
    }
    if (url.includes("/reorder") && method === "POST") {
      const id = url.split("/issues/")[1].split("/reorder")[0];
      const body = JSON.parse(String(init?.body ?? "{}")) as { position: number };
      reorderCalls.push({ id, position: body.position });
      const found = issues.find((i) => i.id === id);
      if (found) {
        found.position = body.position;
        return json({ ...found });
      }
      return json({ code: "not_found", message: "not found" }, 404);
    }
    if (url.includes("/comments") && method === "POST") {
      if (failComment) {
        return json({ code: "internal", message: "Comment save failed" }, 500);
      }
      const id = url.split("/issues/")[1].split("/comments")[0];
      const body = JSON.parse(String(init?.body ?? "{}")) as { body: string };
      const comment: IssueComment = {
        id: `c-${Date.now()}`,
        issueId: id,
        authorType: "user",
        authorName: "User",
        body: body.body,
        createdAt: "2026-01-03T00:00:00Z",
      };
      commentsByIssue[id] = [...(commentsByIssue[id] ?? []), comment];
      if (onCommentPost) {
        await onCommentPost(comment);
      }
      return json(comment, 201);
    }
    if (url.includes("/links") && method === "POST") {
      return json({ ok: true });
    }
    if (url.includes("/api/v1/sessions/") && url.endsWith("/messages") && method === "POST") {
      const sessionId = url.split("/sessions/")[1].split("/messages")[0];
      const body = JSON.parse(String(init?.body ?? "{}")) as { text: string };
      sentMessages.push({ sessionId, text: body.text });
      return json({ sessionId, messageId: "m-1", queued: false });
    }
    if (url.includes("/issues/by-number/") && method === "GET") {
      const num = Number(url.split("/by-number/")[1]);
      const found = issues.find((i) => i.number === num);
      if (!found) return json({ code: "not_found", message: "not found" }, 404);
      return json({ issue: found, comments: commentsByIssue[found.id] ?? [], links: [] });
    }
    if (url.includes("/api/v1/issues/") && method === "GET") {
      const id = url.split("/issues/")[1];
      const found = issues.find((i) => i.id === id);
      if (!found) return json({ code: "not_found", message: "not found" }, 404);
      return json({ issue: found, comments: commentsByIssue[id] ?? [], links: [] });
    }
    if (url.includes("/api/v1/issues/") && method === "PATCH") {
      if (failPatch) {
        return json({ code: "internal", message: "Patch rejected by server" }, 500);
      }
      const id = url.split("/issues/")[1];
      const body = JSON.parse(String(init?.body ?? "{}")) as Partial<Issue>;
      const found = issues.find((i) => i.id === id);
      if (!found) return json({ code: "not_found", message: "not found" }, 404);
      Object.assign(found, body);
      return json({ ...found });
    }

    return json({ ok: true });
  });

  return { fetchMock, sentMessages, issues, moveCalls, reorderCalls };
}

function RoutedKanbanBoard() {
  const { route } = useRouter();
  if (route.kind !== "issues") return null;
  return <KanbanBoardView spaceId={route.spaceId} issueId={route.issueId} />;
}

function renderBoard(options: MockBoardOptions = {}, initialIssueId?: string) {
  const { fetchMock, sentMessages, issues, moveCalls, reorderCalls } = createBoardMockFetch(options);
  const client = new HorsieApiClient({ fetchImpl: fetchMock });
  const stream = new TestEventStream();
  const utils = render(
    <RouterProvider
      initialRoute={{ kind: "issues", spaceId: "sp-dev", issueId: initialIssueId }}
    >
      <AppStoreProvider client={client} stream={stream}>
        <RoutedKanbanBoard />
      </AppStoreProvider>
    </RouterProvider>,
  );
  return { ...utils, fetchMock, sentMessages, issues, moveCalls, reorderCalls, stream };
}

describe("KanbanBoardView component", () => {
  it("renders 4 columns, supports quick-add into Todo, and filters by search", async () => {
    renderBoard();

    const todoCol = await screen.findByTestId("kanban-col-Todo");
    expect(within(todoCol).getByText("Build Kanban board")).toBeInTheDocument();
    expect(screen.getByTestId("kanban-col-InProgress")).toBeInTheDocument();
    expect(screen.getByTestId("kanban-col-Review")).toBeInTheDocument();
    expect(screen.getByTestId("kanban-col-Done")).toBeInTheDocument();

    // Quick add a new issue
    const quickInput = screen.getByLabelText("Quick add issue to Todo");
    fireEvent.change(quickInput, { target: { value: "Ship Phase 3 PR" } });
    fireEvent.submit(quickInput.closest("form")!);

    expect(await within(todoCol).findByText("Ship Phase 3 PR")).toBeInTheDocument();

    // Instant search filters cards
    const searchInput = screen.getByLabelText("Search issues");
    fireEvent.change(searchInput, { target: { value: "keyboard" } });
    expect(screen.queryByText("Build Kanban board")).not.toBeInTheDocument();
    expect(screen.getByText("Add keyboard shortcuts")).toBeInTheDocument();
  });

  it("rolls back optimistic quick-move and shows an error banner when the move request fails", async () => {
    renderBoard({ failMove: true });

    const todoCol = await screen.findByTestId("kanban-col-Todo");
    expect(within(todoCol).getByText("Build Kanban board")).toBeInTheDocument();

    const moveRightBtn = screen.getByLabelText("Move #1 to In Progress");
    fireEvent.click(moveRightBtn);

    // After failed POST /move, card rolls back to Todo and error alert appears
    expect(await screen.findByRole("alert")).toHaveTextContent("Simulated server failure");
    await waitFor(() => {
      expect(within(screen.getByTestId("kanban-col-Todo")).getByText("Build Kanban board")).toBeInTheDocument();
    });
  });

  it("opens Issue Detail drawer, posts a comment, and shows Send to Space Bot only when a bot exists", async () => {
    const { sentMessages } = renderBoard({ hasBot: true }, "iss-1");

    const drawer = await screen.findByTestId("issue-detail-drawer");
    expect(await within(drawer).findByText("Build Kanban board")).toBeInTheDocument();
    expect(await within(drawer).findByText("Looking into this now.")).toBeInTheDocument();

    // Add comment
    const commentBox = within(drawer).getByLabelText("Add a comment");
    fireEvent.change(commentBox, { target: { value: "Verified on desktop and web." } });
    fireEvent.click(within(drawer).getByRole("button", { name: "Comment" }));
    expect(await within(drawer).findByText("Verified on desktop and web.")).toBeInTheDocument();

    // Send to Space Bot button is present and dispatches message
    const sendBtn = within(drawer).getByRole("button", { name: /Send to Space Bot/i });
    fireEvent.click(sendBtn);
    await waitFor(() => {
      expect(sentMessages).toHaveLength(1);
    });
    expect(sentMessages[0].sessionId).toBe("sess-bot-dev");
    expect(sentMessages[0].text).toContain("#HorsieDev/1");
  });

  it("hides Send to Space Bot when the space has no bot", async () => {
    renderBoard({ hasBot: false }, "iss-1");

    const drawer = await screen.findByTestId("issue-detail-drawer");
    expect(await within(drawer).findByText("Build Kanban board")).toBeInTheDocument();
    expect(within(drawer).queryByRole("button", { name: /Send to Space Bot/i })).not.toBeInTheDocument();
  });

  it("shows an inline error alert inside the drawer and preserves drafts on mutation failure", async () => {
    renderBoard({ failComment: true, failPatch: true }, "iss-1");

    const drawer = await screen.findByTestId("issue-detail-drawer");
    expect(await within(drawer).findByText("Build Kanban board")).toBeInTheDocument();

    // Failing comment submit renders inline alert inside the drawer and keeps draft text
    const commentBox = within(drawer).getByLabelText("Add a comment") as HTMLTextAreaElement;
    fireEvent.change(commentBox, { target: { value: "Do not lose my draft" } });
    fireEvent.click(within(drawer).getByRole("button", { name: "Comment" }));

    const commentAlert = await within(drawer).findByRole("alert");
    expect(commentAlert).toHaveTextContent("Comment save failed");
    expect(commentBox.value).toBe("Do not lose my draft");

    // Failing title edit renders inline alert inside drawer and keeps title editor open with draft
    fireEvent.click(within(drawer).getByTitle("Click to edit title"));
    const titleInput = within(drawer).getByLabelText("Issue title") as HTMLInputElement;
    fireEvent.change(titleInput, { target: { value: "Unsaved new title" } });
    fireEvent.keyDown(titleInput, { key: "Enter" });

    await waitFor(() => {
      expect(within(drawer).getByRole("alert")).toHaveTextContent("Patch rejected by server");
    });
    expect((within(drawer).getByLabelText("Issue title") as HTMLInputElement).value).toBe(
      "Unsaved new title",
    );
  });

  it("flushes edited title and description and sends updated content to Space Bot", async () => {
    const { sentMessages } = renderBoard({ hasBot: true }, "iss-1");

    const drawer = await screen.findByTestId("issue-detail-drawer");
    expect(await within(drawer).findByText("Build Kanban board")).toBeInTheDocument();

    // Start editing title without committing
    fireEvent.click(within(drawer).getByTitle("Click to edit title"));
    const titleInput = within(drawer).getByLabelText("Issue title");
    fireEvent.change(titleInput, { target: { value: "Updated Kanban title" } });

    // Start editing description without clicking Save
    fireEvent.click(within(drawer).getByRole("button", { name: "Edit" }));
    const descArea = within(drawer).getByLabelText("Issue description");
    fireEvent.change(descArea, { target: { value: "Freshly flushed description body" } });

    // Click Send to Space Bot while both editors are open
    fireEvent.click(within(drawer).getByRole("button", { name: /Send to Space Bot/i }));

    await waitFor(() => {
      expect(sentMessages).toHaveLength(1);
    });
    expect(sentMessages[0].text).toContain("Updated Kanban title");
    expect(sentMessages[0].text).toContain("Freshly flushed description body");
    expect(sentMessages[0].text).not.toContain("Build Kanban board");
    expect(sentMessages[0].text).not.toContain("Initial **markdown** description");
  });

  it("deduplicates comments when an overlapping SSE IssueUpdated refresh returns the same comment", async () => {
    let releasePost!: () => void;
    let streamRef!: TestEventStream;
    let issuesRef!: Issue[];

    const rendered = renderBoard(
      {
        onCommentPost: async () => {
          // Simulate SSE IssueUpdated arriving before the POST response resolves
          act(() => {
            streamRef.push({
              kind: "event",
              event: {
                type: "IssueUpdated",
                value: { issue: { ...issuesRef[0] } },
              },
            });
          });
          await new Promise<void>((resolve) => {
            releasePost = resolve;
          });
        },
      },
      "iss-1",
    );
    streamRef = rendered.stream;
    issuesRef = rendered.issues;

    const drawer = await screen.findByTestId("issue-detail-drawer");
    expect(await within(drawer).findByText("Looking into this now.")).toBeInTheDocument();

    const commentBox = within(drawer).getByLabelText("Add a comment");
    fireEvent.change(commentBox, { target: { value: "Race-condition safe comment" } });
    fireEvent.click(within(drawer).getByRole("button", { name: "Comment" }));

    // Wait for SSE-triggered detail refresh to render the comment
    expect(await within(drawer).findByText("Race-condition safe comment")).toBeInTheDocument();

    // Now resolve the in-flight POST /comments response with the exact same comment id
    await act(async () => {
      releasePost();
    });

    // Comment must appear exactly once
    await waitFor(() => {
      expect(within(drawer).getAllByText("Race-condition safe comment")).toHaveLength(1);
    });
  });

  it("filters via GitHub-style query qualifiers, updates header count badge, and closes numeric-route drawer on IssueDeleted SSE", async () => {
    const { stream } = renderBoard({}, "1");

    const drawer = await screen.findByTestId("issue-detail-drawer");
    expect(await within(drawer).findByText("Build Kanban board")).toBeInTheDocument();

    const searchInput = screen.getByLabelText("Search issues") as HTMLInputElement;
    expect(screen.getByTestId("kanban-issue-count")).toHaveTextContent("2");

    // Structured label + status query filters across lanes and updates count badge
    fireEvent.change(searchInput, { target: { value: "label:ui status:todo" } });
    expect(screen.getByTestId("kanban-issue-count")).toHaveTextContent("1 of 2");
    expect(within(screen.getByTestId("kanban-col-Todo")).getByText("Build Kanban board")).toBeInTheDocument();
    expect(screen.queryByText("Add keyboard shortcuts")).not.toBeInTheDocument();

    // Negated qualifier excludes Todo
    fireEvent.change(searchInput, { target: { value: "-status:todo" } });
    expect(screen.getByTestId("kanban-issue-count")).toHaveTextContent("1 of 2");
    expect(
      within(screen.getByTestId("kanban-col-Todo")).queryByText("Build Kanban board"),
    ).not.toBeInTheDocument();
    expect(
      within(screen.getByTestId("kanban-col-InProgress")).getByText("Add keyboard shortcuts"),
    ).toBeInTheDocument();

    // Clear button restores full board
    fireEvent.click(screen.getByLabelText("Clear search"));
    expect(searchInput.value).toBe("");
    expect(screen.getByTestId("kanban-issue-count")).toHaveTextContent("2");

    // IssueDeleted SSE with UUID closes the drawer even though it was opened via numeric route "1"
    act(() => {
      stream.push({
        kind: "event",
        event: {
          type: "IssueDeleted",
          value: { spaceId: "sp-dev", issueId: "iss-1" },
        },
      });
    });

    await waitFor(() => {
      expect(screen.queryByTestId("issue-detail-drawer")).not.toBeInTheDocument();
    });
  });
});

describe("boardLogic: per-lane sorting & localStorage persistence", () => {
  const sampleItems: BoardIssueItem[] = [
    makeItem({
      id: "a",
      number: 10,
      title: "Alpha",
      status: "Todo",
      position: 2,
      createdAt: "2026-01-03T10:00:00Z",
      updatedAt: "2026-01-05T10:00:00Z",
    }),
    makeItem({
      id: "b",
      number: 5,
      title: "Beta",
      status: "Todo",
      position: 0,
      createdAt: "2026-01-01T10:00:00Z",
      updatedAt: "2026-01-06T10:00:00Z",
    }),
    makeItem({
      id: "c",
      number: 20,
      title: "Gamma",
      status: "Todo",
      position: 1,
      createdAt: "2026-01-03T10:00:00Z",
      updatedAt: "2026-01-06T10:00:00Z",
    }),
  ];

  it("sorts deterministically for every LaneSortMode without mutating positions", () => {
    const originalPositions = sampleItems.map((it) => it.issue.position);

    const byMode = (mode: Parameters<typeof compareIssuesForSort>[2]) =>
      sampleItems
        .slice()
        .sort((x, y) => compareIssuesForSort(x, y, mode))
        .map((it) => it.issue.number);

    expect(byMode("priority")).toEqual([5, 20, 10]);
    // updatedAt ties (2026-01-06) break by number DESC -> 20 before 5
    expect(byMode("updated_desc")).toEqual([20, 5, 10]);
    // createdAt ties (2026-01-03) break by number DESC -> 20 before 10
    expect(byMode("created_desc")).toEqual([20, 10, 5]);
    // createdAt ties (2026-01-03) break by number ASC -> 10 before 20
    expect(byMode("created_asc")).toEqual([5, 10, 20]);
    expect(byMode("number_desc")).toEqual([20, 10, 5]);
    expect(byMode("number_asc")).toEqual([5, 10, 20]);

    // Positions remain untouched
    expect(sampleItems.map((it) => it.issue.position)).toEqual(originalPositions);
  });

  it("sorts each lane independently via groupByColumn", () => {
    const items: BoardIssueItem[] = [
      makeItem({
        id: "t-1",
        number: 1,
        title: "Todo low pos",
        status: "Todo",
        position: 0,
        updatedAt: "2026-01-01T00:00:00Z",
      }),
      makeItem({
        id: "t-2",
        number: 2,
        title: "Todo higher pos but newer",
        status: "Todo",
        position: 1,
        updatedAt: "2026-01-09T00:00:00Z",
      }),
      makeItem({
        id: "d-1",
        number: 3,
        title: "Done older",
        status: "Done",
        position: 0,
        updatedAt: "2026-01-02T00:00:00Z",
      }),
      makeItem({
        id: "d-2",
        number: 4,
        title: "Done recently updated",
        status: "Done",
        position: 1,
        updatedAt: "2026-01-10T00:00:00Z",
      }),
    ];

    const grouped = groupByColumn(items, { Todo: "priority", Done: "updated_desc" });
    expect(grouped.Todo.map((i) => i.issue.id)).toEqual(["t-1", "t-2"]);
    expect(grouped.Done.map((i) => i.issue.id)).toEqual(["d-2", "d-1"]);
  });

  it("persists, validates, and safely handles storage failures for lane sort settings", () => {
    const map = new Map<string, string>();
    const fakeStorage = {
      getItem: (k: string) => map.get(k) ?? null,
      setItem: (k: string, v: string) => {
        map.set(k, v);
      },
    };

    saveLaneSorts({ Done: "updated_desc", Review: "number_desc" }, fakeStorage);
    expect(loadLaneSorts(fakeStorage)).toEqual({
      Todo: "priority",
      InProgress: "priority",
      Review: "number_desc",
      Done: "updated_desc",
    });

    // Invalid sort modes and unknown keys fall back to "priority"
    map.set(
      LANE_SORT_STORAGE_KEY,
      JSON.stringify({
        Todo: "invalid_mode",
        Done: "created_desc",
        UnknownLane: "number_asc",
      }),
    );
    expect(loadLaneSorts(fakeStorage)).toEqual({
      Todo: "priority",
      InProgress: "priority",
      Review: "priority",
      Done: "created_desc",
    });

    // Malformed JSON and non-object JSON fall back safely
    map.set(LANE_SORT_STORAGE_KEY, "{not-valid-json");
    expect(loadLaneSorts(fakeStorage)).toEqual({
      Todo: "priority",
      InProgress: "priority",
      Review: "priority",
      Done: "priority",
    });
    map.set(LANE_SORT_STORAGE_KEY, JSON.stringify(["updated_desc"]));
    expect(loadLaneSorts(fakeStorage)).toEqual({
      Todo: "priority",
      InProgress: "priority",
      Review: "priority",
      Done: "priority",
    });

    // SSR (null storage) and private-mode throwing storage never throw
    expect(loadLaneSorts(null)).toEqual({
      Todo: "priority",
      InProgress: "priority",
      Review: "priority",
      Done: "priority",
    });
    const throwingStorage = {
      getItem: () => {
        throw new Error("SecurityError");
      },
      setItem: () => {
        throw new Error("QuotaExceededError");
      },
    };
    expect(() => saveLaneSorts({ Done: "updated_desc" }, throwingStorage)).not.toThrow();
    expect(loadLaneSorts(throwingStorage)).toEqual({
      Todo: "priority",
      InProgress: "priority",
      Review: "priority",
      Done: "priority",
    });
  });
});

describe("KanbanBoardView: per-lane sorting", () => {
  beforeEach(() => {
    window.localStorage.removeItem(LANE_SORT_STORAGE_KEY);
  });

  afterEach(() => {
    window.localStorage.removeItem(LANE_SORT_STORAGE_KEY);
  });

  function getCardNumbersInColumn(status: Issue["status"]): string[] {
    const col = screen.getByTestId(`kanban-col-${status}`);
    return Array.from(col.querySelectorAll("[data-testid^='kanban-card-']")).map(
      (el) => el.getAttribute("data-testid") ?? "",
    );
  }

  function makeMultiLaneIssues(): Issue[] {
    return [
      makeIssue({
        id: "t-1",
        number: 10,
        title: "Todo top priority",
        status: "Todo",
        position: 0,
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-01T00:00:00Z",
      }),
      makeIssue({
        id: "t-2",
        number: 30,
        title: "Todo second priority",
        status: "Todo",
        position: 1,
        createdAt: "2026-01-02T00:00:00Z",
        updatedAt: "2026-01-05T00:00:00Z",
      }),
      makeIssue({
        id: "p-1",
        number: 20,
        title: "In progress task",
        status: "InProgress",
        position: 0,
        createdAt: "2026-01-03T00:00:00Z",
        updatedAt: "2026-01-03T00:00:00Z",
      }),
      makeIssue({
        id: "d-1",
        number: 1,
        title: "Done older update",
        status: "Done",
        position: 0,
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-02T00:00:00Z",
      }),
      makeIssue({
        id: "d-2",
        number: 2,
        title: "Done newest update",
        status: "Done",
        position: 1,
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-10T00:00:00Z",
      }),
    ];
  }

  it("sorts lanes independently, highlights active non-default sort, closes menu on Escape/outside click, and never calls move/reorder APIs", async () => {
    const { moveCalls, reorderCalls, issues } = renderBoard({
      initialIssues: makeMultiLaneIssues(),
    });

    await screen.findByText("Todo top priority");
    expect(getCardNumbersInColumn("Todo")).toEqual(["kanban-card-10", "kanban-card-30"]);
    expect(getCardNumbersInColumn("Done")).toEqual(["kanban-card-1", "kanban-card-2"]);

    // Open Done sort menu
    const doneSortBtn = screen.getByLabelText("Sort Done issues");
    fireEvent.click(doneSortBtn);
    const doneMenu = screen.getByTestId("kanban-col-sort-menu-Done");
    expect(within(doneMenu).getAllByRole("menuitemradio")).toHaveLength(6);
    expect(
      within(doneMenu).getByRole("menuitemradio", { name: "Priority (Manual)" }),
    ).toHaveAttribute("aria-checked", "true");

    // Select Recently Updated for Done
    fireEvent.click(within(doneMenu).getByRole("menuitemradio", { name: "Recently Updated" }));

    // Menu closes on selection
    expect(screen.queryByTestId("kanban-col-sort-menu-Done")).not.toBeInTheDocument();

    // Done re-orders by updatedAt DESC while Todo stays in Priority order
    expect(getCardNumbersInColumn("Done")).toEqual(["kanban-card-2", "kanban-card-1"]);
    expect(getCardNumbersInColumn("Todo")).toEqual(["kanban-card-10", "kanban-card-30"]);

    // Active indicator shown on Done, not on Todo
    expect(screen.getByTestId("kanban-col-sort-active-Done")).toBeInTheDocument();
    expect(screen.queryByTestId("kanban-col-sort-active-Todo")).not.toBeInTheDocument();

    // Re-open Done sort menu to check hint & Escape close
    fireEvent.click(doneSortBtn);
    expect(screen.getByText("Switch to Priority to reorder")).toBeInTheDocument();
    fireEvent.keyDown(document, { key: "Escape" });
    expect(screen.queryByTestId("kanban-col-sort-menu-Done")).not.toBeInTheDocument();

    // Re-open and close on outside click
    fireEvent.click(doneSortBtn);
    expect(screen.getByTestId("kanban-col-sort-menu-Done")).toBeInTheDocument();
    fireEvent.mouseDown(document.body);
    expect(screen.queryByTestId("kanban-col-sort-menu-Done")).not.toBeInTheDocument();

    // Strictly display-only: zero server move/reorder calls and unchanged positions
    expect(moveCalls).toHaveLength(0);
    expect(reorderCalls).toHaveLength(0);
    expect(issues.find((i) => i.id === "d-1")?.position).toBe(0);
    expect(issues.find((i) => i.id === "d-2")?.position).toBe(1);
  });

  it("remembers per-lane sort settings across remount via localStorage", async () => {
    const first = renderBoard({ initialIssues: makeMultiLaneIssues() });
    await screen.findByText("Todo top priority");

    fireEvent.click(screen.getByLabelText("Sort Done issues"));
    fireEvent.click(screen.getByRole("menuitemradio", { name: "Recently Updated" }));

    fireEvent.click(screen.getByLabelText("Sort Todo issues"));
    fireEvent.click(screen.getByRole("menuitemradio", { name: "Issue # (High → Low)" }));

    expect(getCardNumbersInColumn("Todo")).toEqual(["kanban-card-30", "kanban-card-10"]);
    expect(getCardNumbersInColumn("Done")).toEqual(["kanban-card-2", "kanban-card-1"]);

    const stored = JSON.parse(window.localStorage.getItem(LANE_SORT_STORAGE_KEY) ?? "{}");
    expect(stored.Todo).toBe("number_desc");
    expect(stored.Done).toBe("updated_desc");

    first.unmount();

    // Remount fresh board -> remembered sorts apply immediately
    renderBoard({ initialIssues: makeMultiLaneIssues() });
    await screen.findByText("Todo top priority");

    expect(getCardNumbersInColumn("Todo")).toEqual(["kanban-card-30", "kanban-card-10"]);
    expect(getCardNumbersInColumn("Done")).toEqual(["kanban-card-2", "kanban-card-1"]);
    expect(screen.getByTestId("kanban-col-sort-Todo")).toHaveAttribute("data-sort-mode", "number_desc");
    expect(screen.getByTestId("kanban-col-sort-Done")).toHaveAttribute("data-sort-mode", "updated_desc");
  });

  it("disables within-lane drag-reorder when sort !== priority while still allowing cross-lane moves", async () => {
    const { moveCalls, reorderCalls } = renderBoard({ initialIssues: makeMultiLaneIssues() });
    await screen.findByText("Todo top priority");

    // Sort Todo by Issue # (High → Low) so #30 is above #10
    fireEvent.click(screen.getByLabelText("Sort Todo issues"));
    fireEvent.click(screen.getByRole("menuitemradio", { name: "Issue # (High → Low)" }));
    expect(getCardNumbersInColumn("Todo")).toEqual(["kanban-card-30", "kanban-card-10"]);

    const makeDataTransfer = (id: string) => ({
      effectAllowed: "move",
      dropEffect: "move",
      setData: vi.fn(),
      getData: () => id,
    });

    // 1) Within-lane drag in custom-sorted Todo must be ignored (no reorder, no move)
    const card30 = screen.getByTestId("kanban-card-30");
    const card10 = screen.getByTestId("kanban-card-10");
    const todoCol = screen.getByTestId("kanban-col-Todo");
    const dtSameLane = makeDataTransfer("t-2");

    fireEvent.dragStart(card30, { dataTransfer: dtSameLane });
    fireEvent.dragOver(card10, { dataTransfer: dtSameLane, clientY: 100 });
    fireEvent.drop(card10, { dataTransfer: dtSameLane, clientY: 100 });
    fireEvent.dragOver(todoCol, { dataTransfer: dtSameLane });
    fireEvent.drop(todoCol, { dataTransfer: dtSameLane });
    fireEvent.dragEnd(card30);

    expect(reorderCalls).toHaveLength(0);
    expect(moveCalls).toHaveLength(0);

    // 2) Cross-lane drag from InProgress (#20) into custom-sorted Todo MUST move status cleanly
    const card20 = screen.getByTestId("kanban-card-20");
    const dtCrossLane = makeDataTransfer("p-1");

    fireEvent.dragStart(card20, { dataTransfer: dtCrossLane });
    fireEvent.dragOver(card30, { dataTransfer: dtCrossLane, clientY: 0 });
    fireEvent.drop(card30, { dataTransfer: dtCrossLane, clientY: 0 });
    fireEvent.dragEnd(card20);

    await waitFor(() => {
      expect(moveCalls).toHaveLength(1);
    });
    // Appends to end of Todo manual positions (index 2) without rewriting #10 or #30 priorities
    expect(moveCalls[0]).toEqual({ id: "p-1", status: "Todo", position: 2 });
    expect(reorderCalls).toHaveLength(0);
    // Display order in Todo follows number_desc: #30, #20, #10
    expect(getCardNumbersInColumn("Todo")).toEqual([
      "kanban-card-30",
      "kanban-card-20",
      "kanban-card-10",
    ]);

    // 3) Switching Todo back to Priority re-enables within-lane drag reorder
    fireEvent.click(screen.getByLabelText("Sort Todo issues"));
    fireEvent.click(screen.getByRole("menuitemradio", { name: "Priority (Manual)" }));
    expect(getCardNumbersInColumn("Todo")).toEqual([
      "kanban-card-10",
      "kanban-card-30",
      "kanban-card-20",
    ]);

    const dtPriority = makeDataTransfer("t-1");
    const topCard = screen.getByTestId("kanban-card-10");
    const bottomCard = screen.getByTestId("kanban-card-20");
    fireEvent.dragStart(topCard, { dataTransfer: dtPriority });
    fireEvent.dragOver(bottomCard, { dataTransfer: dtPriority, clientY: 100 });
    fireEvent.drop(bottomCard, { dataTransfer: dtPriority, clientY: 100 });
    fireEvent.dragEnd(topCard);

    await waitFor(() => {
      expect(reorderCalls).toHaveLength(1);
    });
    expect(reorderCalls[0]).toEqual({ id: "t-1", position: 2 });
  });

  it("re-sorts lanes according to their remembered sort mode on live SSE updates", async () => {
    const { stream, issues } = renderBoard({ initialIssues: makeMultiLaneIssues() });
    await screen.findByText("Todo top priority");

    // Sort Done by Recently Updated while Todo stays Priority
    fireEvent.click(screen.getByLabelText("Sort Done issues"));
    fireEvent.click(screen.getByRole("menuitemradio", { name: "Recently Updated" }));
    expect(getCardNumbersInColumn("Done")).toEqual(["kanban-card-2", "kanban-card-1"]);

    // SSE IssueUpdated bumps d-1's updatedAt above d-2 -> d-1 jumps to top of Done
    act(() => {
      stream.push({
        kind: "event",
        event: {
          type: "IssueUpdated",
          value: {
            issue: {
              ...issues.find((i) => i.id === "d-1")!,
              updatedAt: "2026-01-20T00:00:00Z",
            },
          },
        },
      });
    });
    expect(getCardNumbersInColumn("Done")).toEqual(["kanban-card-1", "kanban-card-2"]);

    // SSE IssueUpdated creates a brand-new Done issue with an even newer updatedAt
    act(() => {
      stream.push({
        kind: "event",
        event: {
          type: "IssueUpdated",
          value: {
            issue: makeIssue({
              id: "d-3",
              number: 99,
              title: "Freshly done via SSE",
              status: "Done",
              position: 5,
              createdAt: "2026-01-25T00:00:00Z",
              updatedAt: "2026-01-25T00:00:00Z",
            }),
          },
        },
      });
    });
    expect(getCardNumbersInColumn("Done")).toEqual([
      "kanban-card-99",
      "kanban-card-1",
      "kanban-card-2",
    ]);

    // SSE IssueDeleted removes d-1 and preserves sorted order of remaining Done cards
    act(() => {
      stream.push({
        kind: "event",
        event: {
          type: "IssueDeleted",
          value: { spaceId: "sp-dev", issueId: "d-1" },
        },
      });
    });
    expect(getCardNumbersInColumn("Done")).toEqual(["kanban-card-99", "kanban-card-2"]);
  });
});
