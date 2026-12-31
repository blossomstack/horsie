import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { HorsieApiClient, HorsieEventStream } from "../api";
import type { BoardIssueItem, Issue, IssueLabel } from "../api/issues";
import { KanbanBoardView } from "../features/kanban";
import {
  applyOptimisticMove,
  applySseIssueDeleted,
  applySseIssueUpdated,
  filterBoardItems,
  groupByColumn,
} from "../features/kanban/boardLogic";
import { AppStoreProvider, RouterProvider } from "../state";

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
});

interface MockBoardOptions {
  hasBot?: boolean;
  failMove?: boolean;
}

function createBoardMockFetch(options: MockBoardOptions = {}) {
  const { hasBot = true, failMove = false } = options;
  let nextNum = 3;
  const issues: Issue[] = [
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
  const commentsByIssue: Record<string, Array<Record<string, unknown>>> = {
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
      const found = issues.find((i) => i.id === id);
      if (found) {
        found.status = body.status;
        if (body.position !== undefined) found.position = body.position;
        return json(found);
      }
      return json({ code: "not_found", message: "not found" }, 404);
    }
    if (url.includes("/comments") && method === "POST") {
      const id = url.split("/issues/")[1].split("/comments")[0];
      const body = JSON.parse(String(init?.body ?? "{}")) as { body: string };
      const comment = {
        id: `c-${Date.now()}`,
        issueId: id,
        authorType: "user",
        authorName: "User",
        body: body.body,
        createdAt: "2026-01-03T00:00:00Z",
      };
      commentsByIssue[id] = [...(commentsByIssue[id] ?? []), comment];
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
    if (url.includes("/api/v1/issues/") && method === "GET") {
      const id = url.split("/issues/")[1];
      const found = issues.find((i) => i.id === id);
      if (!found) return json({ code: "not_found", message: "not found" }, 404);
      return json({ issue: found, comments: commentsByIssue[id] ?? [], links: [] });
    }
    if (url.includes("/api/v1/issues/") && method === "PATCH") {
      const id = url.split("/issues/")[1];
      const body = JSON.parse(String(init?.body ?? "{}")) as Partial<Issue>;
      const found = issues.find((i) => i.id === id);
      if (!found) return json({ code: "not_found", message: "not found" }, 404);
      Object.assign(found, body);
      return json(found);
    }

    return json({ ok: true });
  });

  return { fetchMock, sentMessages };
}

function renderBoard(options: MockBoardOptions = {}, initialIssueId?: string) {
  const { fetchMock, sentMessages } = createBoardMockFetch(options);
  const client = new HorsieApiClient({ fetchImpl: fetchMock });
  const stream = new HorsieEventStream();
  const utils = render(
    <RouterProvider
      initialRoute={{ kind: "issues", spaceId: "sp-dev", issueId: initialIssueId }}
    >
      <AppStoreProvider client={client} stream={stream}>
        <KanbanBoardView spaceId="sp-dev" issueId={initialIssueId} />
      </AppStoreProvider>
    </RouterProvider>,
  );
  return { ...utils, fetchMock, sentMessages };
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
});
