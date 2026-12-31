import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Space, SseListener } from "../api";
import type { CommsFeedItem, CommsFeedResponse, ListCommsFeedParams } from "../api/comms";
import { CommsView } from "../features/comms/CommsView";
import { CommsMessageBubble } from "../features/comms/CommsMessageBubble";

const listCommsFeedMock = vi.fn<(params?: ListCommsFeedParams) => Promise<CommsFeedResponse>>();
const navigateMock = vi.fn();

let listeners = new Set<SseListener>();

const SPACES: Space[] = [
  {
    id: "__horsie_root__",
    name: "Horsie",
    createdAt: "2026-12-30T00:00:00Z",
    computerControlEnabled: false,
    computerControlAllowedApps: [],
    workspaceDir: "/tmp/root",
    isRoot: true,
  },
  {
    id: "sp-eng",
    name: "Engineering",
    createdAt: "2026-12-30T00:00:00Z",
    computerControlEnabled: false,
    computerControlAllowedApps: [],
    workspaceDir: "/tmp/eng",
    isRoot: false,
  },
  {
    id: "sp-mkt",
    name: "Marketing",
    createdAt: "2026-12-30T00:00:00Z",
    computerControlEnabled: false,
    computerControlAllowedApps: [],
    workspaceDir: "/tmp/mkt",
    isRoot: false,
  },
];

vi.mock("../api/comms", async () => {
  const actual = await vi.importActual<typeof import("../api/comms")>("../api/comms");
  return {
    ...actual,
    listCommsFeed: (params?: ListCommsFeedParams) => listCommsFeedMock(params),
  };
});

vi.mock("../state", () => ({
  useAppStore: () => ({
    spaces: SPACES,
    rootSpace: SPACES[0],
    botsBySpace: {},
    subscribeToEvents: (listener: SseListener) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  }),
  useRouter: () => ({
    navigate: navigateMock,
  }),
}));

function makeItem(id: string, overrides: Partial<CommsFeedItem> = {}): CommsFeedItem {
  return {
    id,
    sourceKind: "maintainer_to_user",
    createdAt: "2026-12-30T10:00:00Z",
    senderType: "bot",
    senderName: "Engineering",
    senderSpaceId: "sp-eng",
    recipientAlias: "@You",
    body: `Message ${id}`,
    ...overrides,
  };
}

function emitSse(msg: Parameters<SseListener>[0]) {
  for (const listener of listeners) {
    listener(msg);
  }
}

function getScrollContainer(container: HTMLElement): HTMLDivElement {
  const el = container.querySelector<HTMLDivElement>("div.overflow-y-auto");
  if (!el) throw new Error("Feed scroll container not found");
  return el;
}

function mockScrollMetrics(
  el: HTMLDivElement,
  metrics: { scrollHeight: number; scrollTop: number; clientHeight: number },
) {
  Object.defineProperty(el, "scrollHeight", { value: metrics.scrollHeight, configurable: true });
  Object.defineProperty(el, "scrollTop", {
    value: metrics.scrollTop,
    writable: true,
    configurable: true,
  });
  Object.defineProperty(el, "clientHeight", { value: metrics.clientHeight, configurable: true });
}

describe("CommsView — live SSE auto-scroll, unread pill, resync, and filter race guard", () => {
  let rafSpy: { mockRestore: () => void };
  let origScrollTo: typeof HTMLElement.prototype.scrollTo;

  beforeEach(() => {
    listeners = new Set();
    listCommsFeedMock.mockReset();
    navigateMock.mockReset();
    origScrollTo = HTMLElement.prototype.scrollTo;
    HTMLElement.prototype.scrollTo = vi.fn();
    rafSpy = vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      cb(0);
      return 1;
    });
  });

  afterEach(() => {
    rafSpy.mockRestore();
    HTMLElement.prototype.scrollTo = origScrollTo;
  });

  it("auto-scrolls smoothly on live SSE arrival when near bottom", async () => {
    listCommsFeedMock.mockResolvedValueOnce({ items: [makeItem("m-1")] });

    const { container } = render(<CommsView />);
    expect(await screen.findByText("Message m-1")).toBeInTheDocument();

    const feedEl = getScrollContainer(container);
    const scrollToMock = vi.fn();
    feedEl.scrollTo = scrollToMock;
    mockScrollMetrics(feedEl, { scrollHeight: 1000, scrollTop: 700, clientHeight: 300 });

    act(() => {
      emitSse({
        kind: "event",
        event: {
          type: "CommsFeedItemCreated",
          value: { item: makeItem("m-2") },
        },
      });
    });

    expect(await screen.findByText("Message m-2")).toBeInTheDocument();
    expect(scrollToMock).toHaveBeenCalledWith({ top: 1000, behavior: "smooth" });
    expect(screen.queryByRole("button", { name: /new message/i })).not.toBeInTheDocument();
  });

  it("increments unread pill on live SSE arrival when scrolled up and deduplicates", async () => {
    listCommsFeedMock.mockResolvedValueOnce({ items: [makeItem("m-1")] });

    const { container } = render(<CommsView />);
    expect(await screen.findByText("Message m-1")).toBeInTheDocument();

    const feedEl = getScrollContainer(container);
    const scrollToMock = vi.fn();
    feedEl.scrollTo = scrollToMock;
    // Scroll far away from bottom (distance = 1000 - 100 - 300 = 600 >= 80)
    mockScrollMetrics(feedEl, { scrollHeight: 1000, scrollTop: 100, clientHeight: 300 });
    fireEvent.scroll(feedEl);
    scrollToMock.mockClear();

    act(() => {
      emitSse({
        kind: "event",
        event: {
          type: "CommsFeedItemCreated",
          value: { item: makeItem("m-2") },
        },
      });
      // Duplicate of m-2 should be ignored
      emitSse({
        kind: "event",
        event: {
          type: "CommsFeedItemCreated",
          value: { item: makeItem("m-2") },
        },
      });
    });

    expect(await screen.findByText("Message m-2")).toBeInTheDocument();
    expect(scrollToMock).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: /1 new message$/i })).toBeInTheDocument();

    act(() => {
      emitSse({
        kind: "event",
        event: {
          type: "CommsFeedItemCreated",
          value: { item: makeItem("m-3") },
        },
      });
    });

    expect(screen.getByRole("button", { name: /2 new messages/i })).toBeInTheDocument();

    // Clicking pill scrolls to bottom and clears the pill
    fireEvent.click(screen.getByRole("button", { name: /2 new messages/i }));
    expect(scrollToMock).toHaveBeenCalledWith({ top: 1000, behavior: "smooth" });
    expect(screen.queryByRole("button", { name: /new message/i })).not.toBeInTheDocument();
  });

  it("does not jump scroll on silent SSE resync while user is scrolled up", async () => {
    listCommsFeedMock
      .mockResolvedValueOnce({ items: [makeItem("m-1")] })
      .mockResolvedValueOnce({ items: [makeItem("m-2"), makeItem("m-1")] });

    const { container } = render(<CommsView />);
    expect(await screen.findByText("Message m-1")).toBeInTheDocument();

    const feedEl = getScrollContainer(container);
    const scrollToMock = vi.fn();
    feedEl.scrollTo = scrollToMock;
    mockScrollMetrics(feedEl, { scrollHeight: 1000, scrollTop: 100, clientHeight: 300 });
    fireEvent.scroll(feedEl);
    scrollToMock.mockClear();

    await act(async () => {
      emitSse({ kind: "resync", reason: "reconnect" });
    });

    expect(await screen.findByText("Message m-2")).toBeInTheDocument();
    expect(scrollToMock).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: /1 new message$/i })).toBeInTheDocument();
  });

  it("ignores stale responses when rapidly switching space filters", async () => {
    let resolveEng!: (val: CommsFeedResponse) => void;
    let resolveMkt!: (val: CommsFeedResponse) => void;

    listCommsFeedMock
      .mockResolvedValueOnce({ items: [makeItem("initial")] })
      .mockImplementationOnce(
        () =>
          new Promise<CommsFeedResponse>((resolve) => {
            resolveEng = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise<CommsFeedResponse>((resolve) => {
            resolveMkt = resolve;
          }),
      );

    render(<CommsView />);
    expect(await screen.findByText("Message initial")).toBeInTheDocument();

    const select = screen.getByLabelText("Filter by space");
    fireEvent.change(select, { target: { value: "sp-eng" } });
    fireEvent.change(select, { target: { value: "sp-mkt" } });

    // Confirm first filter's AbortSignal was aborted when second filter started
    expect(listCommsFeedMock.mock.calls[1]?.[0]?.signal?.aborted).toBe(true);
    expect(listCommsFeedMock.mock.calls[2]?.[0]?.signal?.aborted).toBe(false);

    // Resolve the newer request first, then the stale request
    await act(async () => {
      resolveMkt({ items: [makeItem("mkt-only", { senderSpaceId: "sp-mkt" })] });
    });
    expect(await screen.findByText("Message mkt-only")).toBeInTheDocument();

    await act(async () => {
      resolveEng({ items: [makeItem("eng-stale", { senderSpaceId: "sp-eng" })] });
    });

    await waitFor(() => {
      expect(screen.getByText("Message mkt-only")).toBeInTheDocument();
      expect(screen.queryByText("Message eng-stale")).not.toBeInTheDocument();
    });
  });
});

describe("CommsMessageBubble — page links", () => {
  beforeEach(() => navigateMock.mockReset());

  it("opens the Page Viewer when a horsie://page link is clicked", () => {
    const item = makeItem("m-page", {
      body: "Published a page. [Open Page](horsie://page/pg-7)",
    });
    render(
      <CommsMessageBubble
        item={item}
        botsBySpace={{}}
        expanded={false}
        onToggleExpand={() => {}}
        onSelectThread={() => {}}
        onJumpToSpace={() => {}}
        onOpenImage={() => {}}
      />,
    );
    fireEvent.click(screen.getByText("Open Page"));
    expect(navigateMock).toHaveBeenCalledWith({ kind: "page", pageId: "pg-7", spaceId: "sp-eng" });
  });
});

describe("CommsMessageBubble — sender/target labels", () => {
  function renderBubble(item: CommsFeedItem) {
    return render(
      <CommsMessageBubble
        item={item}
        botsBySpace={{}}
        expanded={false}
        onToggleExpand={() => {}}
        onSelectThread={() => {}}
        onJumpToSpace={() => {}}
        onOpenImage={() => {}}
      />,
    );
  }

  it("hides the You → target line on the user's own messages but keeps it accessible", () => {
    renderBubble(
      makeItem("m-user", {
        sourceKind: "user_to_maintainer",
        senderType: "user",
        senderName: "",
        senderSpaceId: undefined,
        recipientAlias: "@Engineering",
        recipientSpaceId: "sp-eng",
        body: "@Engineering ship it",
      }),
    );
    const bubble = screen.getByRole("group", { name: "Your message to @Engineering" });
    expect(bubble).toHaveTextContent("@Engineering ship it");
    expect(screen.queryByText("You")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "@Engineering" })).not.toBeInTheDocument();
  });

  it("shows where Horsie auto-routed a user message", () => {
    renderBubble(
      makeItem("m-auto", {
        sourceKind: "user_to_maintainer",
        senderType: "user",
        senderName: "",
        senderSpaceId: undefined,
        recipientAlias: "@Engineering",
        recipientSpaceId: "sp-eng",
        routedBy: "auto",
        body: "can someone fix the build?",
      }),
    );
    expect(screen.getByRole("group", { name: "Your message to @Engineering" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "@Engineering" })).toBeInTheDocument();
    expect(screen.queryByText("You")).not.toBeInTheDocument();
  });

  it("keeps the sender and target label on agent messages", () => {
    renderBubble(makeItem("m-agent", { recipientAlias: "@Marketing", recipientSpaceId: "sp-mkt" }));
    expect(screen.getByText("Engineering")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "@Marketing" })).toBeInTheDocument();
  });
});
