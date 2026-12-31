import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useEffect, useRef } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { HorsieApiClient, HorsieEventStream } from "../api";
import { QuickSwitcher } from "../features/switcher/QuickSwitcher";
import {
  fuzzyScore,
  parseQuickCreateIssue,
  rankSwitcherItems,
  type SwitcherItem,
} from "../features/switcher/switcherRanking";
import { AppStoreProvider, RouterProvider, useAppStore, useRouter, type AppRoute } from "../state";

describe("fuzzyScore", () => {
  it("ranks exact > prefix > boundary substring > substring > subsequence", () => {
    const exact = fuzzyScore("comms", "Comms")!;
    const prefix = fuzzyScore("com", "Comms")!;
    const boundary = fuzzyScore("web", "Build Web UX")!;
    const inner = fuzzyScore("uil", "Build Web UX")!;
    const subseq = fuzzyScore("bwu", "Build Web UX")!;
    expect(exact).toBeGreaterThan(prefix);
    expect(prefix).toBeGreaterThan(boundary);
    expect(boundary).toBeGreaterThan(inner);
    expect(inner).toBeGreaterThan(subseq);
    expect(subseq).toBeGreaterThan(0);
  });

  it("returns null when characters are missing or out of order", () => {
    expect(fuzzyScore("xyz", "Inbox")).toBeNull();
    expect(fuzzyScore("xobni", "Inbox")).toBeNull();
  });

  it("treats an empty query as a neutral match", () => {
    expect(fuzzyScore("  ", "anything")).toBe(0);
  });

  it("prefers consecutive and word-boundary subsequence hits", () => {
    expect(fuzzyScore("kb", "Kanban Board")!).toBeGreaterThan(fuzzyScore("kb", "kebab")!);
  });
});

const route: AppRoute = { kind: "horsie" };
const items: SwitcherItem[] = [
  { id: "hq:inbox", label: "Inbox", category: "HQ", route },
  { id: "space:dev", label: "HorsieDev", category: "Space", route },
  { id: "s1", label: "Build Web UX", category: "Session", detail: "HorsieDev", route, updatedAt: 1 },
  { id: "s2", label: "Build Web UI", category: "Session", detail: "HorsieDev", route, updatedAt: 5 },
  {
    id: "i12",
    label: "Fix login bug",
    category: "Issue",
    detail: "#HorsieDev/12 · Todo",
    keywords: ["#12", "HorsieDev/12"],
    route,
  },
  { id: "p1", label: "Release checklist", category: "Page", detail: "HorsieDev", route },
];

describe("rankSwitcherItems", () => {
  it("keeps category order for an empty query", () => {
    const ranked = rankSwitcherItems(items, "");
    expect(ranked.map((r) => r.id).slice(0, 2)).toEqual(["hq:inbox", "space:dev"]);
    expect(ranked).toHaveLength(items.length);
  });

  it("puts the best label match first", () => {
    expect(rankSwitcherItems(items, "inbox")[0].id).toBe("hq:inbox");
    expect(rankSwitcherItems(items, "release")[0].id).toBe("p1");
  });

  it("breaks ties by recency", () => {
    const ranked = rankSwitcherItems(items, "build");
    expect(ranked.map((r) => r.id).slice(0, 2)).toEqual(["s2", "s1"]);
  });

  it("matches issue numbers through keywords", () => {
    expect(rankSwitcherItems(items, "#12")[0].id).toBe("i12");
    expect(rankSwitcherItems(items, "horsiedev/12")[0].id).toBe("i12");
  });

  it("drops non-matching items and respects the limit", () => {
    expect(rankSwitcherItems(items, "zzzz")).toEqual([]);
    expect(rankSwitcherItems(items, "", 3)).toHaveLength(3);
  });
});

describe("parseQuickCreateIssue", () => {
  it("parses + and `new issue:` prefixes", () => {
    expect(parseQuickCreateIssue("+ Fix the build")).toBe("Fix the build");
    expect(parseQuickCreateIssue("new issue: Ship it")).toBe("Ship it");
    expect(parseQuickCreateIssue("+")).toBeNull();
    expect(parseQuickCreateIssue("inbox")).toBeNull();
  });
});

// ---- Component ----

const SPACES = [
  {
    id: "__horsie_root__",
    name: "Horsie",
    createdAt: "2026-01-01T00:00:00Z",
    computerControlEnabled: false,
    computerControlAllowedApps: [],
    workspaceDir: "/tmp/root",
    isRoot: true,
  },
  {
    id: "sp-dev",
    name: "HorsieDev",
    createdAt: "2026-01-01T00:00:00Z",
    computerControlEnabled: false,
    computerControlAllowedApps: [],
    workspaceDir: "/tmp/dev",
    isRoot: false,
  },
];

function makeFetch(created: Array<{ url: string; body: unknown }>) {
  return vi.fn<typeof fetch>(async (input, init) => {
    const url = String(input);
    const json = (data: unknown, status = 200) =>
      new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });
    if (url.endsWith("/api/v1/auth/status")) return json({ authRequired: false, authenticated: true });
    if (url.endsWith("/api/v1/spaces")) return json({ spaces: SPACES });
    if (url.endsWith("/api/v1/bots")) return json({ bots: [] });
    if (url.includes("/api/v1/user-inbox")) return json({ openCount: 0, items: [] });
    if (url.includes("/api/v1/sessions")) {
      return json({
        sessions: [
          {
            id: "sess-1",
            spaceId: "sp-dev",
            title: "Build Web UX",
            createdAt: "2026-01-01T00:00:00Z",
            updatedAt: "2026-01-02T00:00:00Z",
            providerId: "native",
            modelId: "m",
            target: { type: "ClaudeCode", value: {} },
            messageCount: 1,
            isRunning: false,
          },
        ],
      });
    }
    if (url.includes("/api/v1/spaces/sp-dev/board")) {
      return json({
        spaceId: "sp-dev",
        issues: [
          {
            issue: {
              id: "iss-12",
              spaceId: "sp-dev",
              number: 12,
              title: "Fix login bug",
              description: "",
              status: "Todo",
              position: 0,
              imagePaths: [],
              createdAt: "2026-01-01T00:00:00Z",
              updatedAt: "2026-01-01T00:00:00Z",
            },
            commentCount: 0,
            linkCount: 0,
          },
        ],
      });
    }
    if (url.includes("/api/v1/spaces/sp-dev/pages")) return json({ pages: [] });
    if (url.endsWith("/api/v1/spaces/sp-dev/issues") && init?.method === "POST") {
      const body = JSON.parse(String(init.body));
      created.push({ url, body });
      return json({
        id: "iss-new",
        spaceId: "sp-dev",
        number: 13,
        title: body.title,
        description: "",
        status: "Todo",
        position: 0,
        imagePaths: [],
        createdAt: "2026-01-01T00:00:00Z",
        updatedAt: "2026-01-01T00:00:00Z",
      });
    }
    return json({ code: "not_found", message: `unhandled ${url}` }, 404);
  });
}

let currentRoute: AppRoute = { kind: "horsie" };

function Probe() {
  const { route } = useRouter();
  const { authPhase, spaces, setQuickSwitcherOpen } = useAppStore();
  useEffect(() => {
    currentRoute = route;
  }, [route]);
  const opened = useRef(false);
  useEffect(() => {
    if (!opened.current && authPhase === "authenticated" && spaces.length > 0) {
      opened.current = true;
      setQuickSwitcherOpen(true);
    }
  }, [authPhase, spaces, setQuickSwitcherOpen]);
  return null;
}

function renderSwitcher(created: Array<{ url: string; body: unknown }> = []) {
  const client = new HorsieApiClient({ fetchImpl: makeFetch(created) });
  return render(
    <RouterProvider initialRoute={{ kind: "horsie" }}>
      <AppStoreProvider client={client} stream={new HorsieEventStream()}>
        <Probe />
        <QuickSwitcher />
      </AppStoreProvider>
    </RouterProvider>,
  );
}

describe("QuickSwitcher component", () => {
  beforeEach(() => {
    currentRoute = { kind: "horsie" };
    window.history.replaceState(null, "", "/hq");
  });

  it("finds sessions and issues fetched on open and navigates with Enter", async () => {
    renderSwitcher();
    const input = await screen.findByLabelText("Quick switcher search");
    expect(await screen.findByText("Fix login bug")).toBeInTheDocument();

    fireEvent.change(input, { target: { value: "web ux" } });
    expect(screen.getAllByRole("option")[0]).toHaveTextContent("Build Web UX");
    fireEvent.keyDown(input, { key: "Enter" });

    await waitFor(() =>
      expect(currentRoute).toEqual({ kind: "session", spaceId: "sp-dev", sessionId: "sess-1" }),
    );
    expect(screen.queryByLabelText("Quick switcher search")).not.toBeInTheDocument();
  });

  it("moves the selection with arrow keys and closes on Escape", async () => {
    renderSwitcher();
    const input = await screen.findByLabelText("Quick switcher search");
    fireEvent.change(input, { target: { value: "comms" } });
    expect(screen.getAllByRole("option")[0]).toHaveAttribute("aria-selected", "true");
    fireEvent.keyDown(input, { key: "ArrowDown" });
    expect(screen.getAllByRole("option")[1]).toHaveAttribute("aria-selected", "true");
    fireEvent.keyDown(input, { key: "Escape" });
    expect(screen.queryByLabelText("Quick switcher search")).not.toBeInTheDocument();
  });

  it("quick-creates an issue with the + prefix", async () => {
    const created: Array<{ url: string; body: unknown }> = [];
    renderSwitcher(created);
    const input = await screen.findByLabelText("Quick switcher search");
    fireEvent.change(input, { target: { value: "+ Ship settings" } });
    expect(screen.getAllByRole("option")[0]).toHaveTextContent("Create issue “Ship settings”");
    fireEvent.keyDown(input, { key: "Enter" });

    await waitFor(() => expect(created).toHaveLength(1));
    expect(created[0].body).toEqual({ title: "Ship settings" });
    await waitFor(() =>
      expect(currentRoute).toEqual({ kind: "issues", spaceId: "sp-dev", issueId: "iss-new" }),
    );
  });
});
