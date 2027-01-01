import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { SessionViewResponse, Space, SseListener } from "../api";
import type { Page, SubmitPageRequest, SubmitPageResponse } from "../api/pages";
import { PageMarkdown } from "../features/pages/PageMarkdown";
import { PageViewer } from "../features/pages/PageViewer";

const getPageMock = vi.fn<(pageId: string) => Promise<Page>>();
const savePageResponsesMock = vi.fn();
const submitPageMock = vi.fn<(pageId: string, req?: SubmitPageRequest) => Promise<SubmitPageResponse>>();
const reopenPageMock = vi.fn<(pageId: string) => Promise<Page>>();
const deletePageMock = vi.fn();
const archivePageMock = vi.fn();
const getPageQaSessionViewMock = vi.fn<(sessionId: string) => Promise<SessionViewResponse>>();
const sendPageQaMessageMock = vi.fn();
const navigateMock = vi.fn();

let listeners = new Set<SseListener>();

const SPACES: Space[] = [
  {
    id: "sp-eng",
    name: "Engineering",
    createdAt: "2026-12-30T00:00:00Z",
    computerControlEnabled: false,
    computerControlAllowedApps: [],
    workspaceDir: "/tmp/eng",
    isRoot: false,
  },
];

vi.mock("../api/pages", async () => {
  const actual = await vi.importActual<typeof import("../api/pages")>("../api/pages");
  return {
    ...actual,
    getPage: (pageId: string) => getPageMock(pageId),
    savePageResponses: (...args: unknown[]) => savePageResponsesMock(...args),
    submitPage: (pageId: string, req?: SubmitPageRequest) => submitPageMock(pageId, req),
    reopenPage: (pageId: string) => reopenPageMock(pageId),
    deletePage: (...args: unknown[]) => deletePageMock(...args),
    archivePage: (...args: unknown[]) => archivePageMock(...args),
    getPageQaSessionView: (sessionId: string) => getPageQaSessionViewMock(sessionId),
    sendPageQaMessage: (...args: unknown[]) => sendPageQaMessageMock(...args),
  };
});

const MOCK_API = {};
const subscribeToEventsMock = (listener: SseListener) => {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
};

vi.mock("../state", () => ({
  useAppStore: () => ({
    api: MOCK_API,
    spaces: SPACES,
    subscribeToEvents: subscribeToEventsMock,
  }),
  useRouter: () => ({
    navigate: navigateMock,
  }),
}));

function buildRichPage(overrides: Partial<Page> = {}): Page {
  return {
    id: "pg-rich",
    spaceId: "sp-eng",
    sessionId: "sess-42",
    title: "Q1 Launch Plan",
    summary: "Review metrics, mocks, and finalize rollout decisions.",
    status: "Open",
    version: 2,
    sections: [
      {
        id: "sec-overview",
        title: "Overview & Metrics",
        blocks: [
          {
            type: "Markdown",
            value: {
              id: "md-1",
              content:
                "See [Related Page](horsie://page/pg-other) and [Unsafe](javascript:alert(1)).\n\n```ts\nconst ok = true;\n```",
            },
          },
          {
            type: "Callout",
            value: {
              id: "call-1",
              tone: "Warning",
              title: "Freeze window",
              content: "No schema migrations after Friday.",
            },
          },
          {
            type: "Metrics",
            value: {
              id: "met-1",
              items: [
                { label: "Latency p99", value: "42ms", caption: "-18% vs baseline" },
                { label: "Error rate", value: "0.02%" },
              ],
            },
          },
          {
            type: "Image",
            value: {
              id: "img-1",
              assetUrl: "/api/v1/pages/pg-rich/assets/hero.png",
              alt: "Dashboard mockup",
              caption: "Updated dashboard layout",
            },
          },
          {
            type: "Choice",
            value: {
              id: "choice-single",
              title: "Rollout track",
              kind: "Single",
              options: [
                { id: "gradual", label: "Gradual 10%", default: true },
                { id: "full", label: "Full 100%", default: false },
              ],
              allowNote: true,
              required: true,
            },
          },
        ],
      },
      {
        id: "sec-signoff",
        title: "Final Sign-Off",
        blocks: [
          {
            type: "Choice",
            value: {
              id: "choice-multi",
              title: "Notify teams",
              kind: "Multi",
              options: [
                { id: "eng", label: "Eng", default: true },
                { id: "ops", label: "Ops", default: false },
              ],
              allowNote: false,
              required: false,
            },
          },
          {
            type: "Choice",
            value: {
              id: "choice-confirm",
              title: "Approve launch?",
              kind: "Confirm",
              options: [],
              allowNote: false,
              required: true,
            },
          },
          {
            type: "Choice",
            value: {
              id: "choice-text",
              title: "Launch notes",
              kind: "Text",
              options: [],
              allowNote: false,
              required: true,
            },
          },
        ],
      },
    ],
    responses: [],
    createdAt: "2026-12-30T10:00:00Z",
    updatedAt: "2026-12-30T10:00:00Z",
    ...overrides,
  };
}

function buildQaSessionView(): SessionViewResponse {
  return {
    session: {
      id: "sess-42",
      spaceId: "sp-eng",
      title: "Launch planning",
      createdAt: "2026-12-30T10:00:00Z",
      updatedAt: "2026-12-30T10:00:00Z",
      providerId: "anthropic",
      modelId: "claude",
      target: { type: "Native", value: { providerId: "anthropic", modelId: "claude" } },
      messageCount: 1,
      isRunning: false,
    },
    messages: [
      {
        id: "m-1",
        role: "Assistant",
        content: [{ type: "Text", value: { text: "I published the launch plan page." } }],
        createdAt: "2026-12-30T10:01:00Z",
      },
    ],
    hasMoreMessages: false,
    usage: {
      sessionId: "sess-42",
      contextUsed: 0,
      totalInputTokens: 0,
      totalOutputTokens: 0,
      totalCacheReadTokens: 0,
      totalCacheWriteTokens: 0,
      turnsWithUsage: 0,
    },
    activeSubagents: [],
    pendingMessages: [],
  };
}

describe("PageViewer component", () => {
  beforeEach(() => {
    listeners = new Set();
    getPageMock.mockReset();
    savePageResponsesMock.mockReset();
    submitPageMock.mockReset();
    reopenPageMock.mockReset();
    deletePageMock.mockReset();
    getPageQaSessionViewMock.mockReset();
    sendPageQaMessageMock.mockReset();
    navigateMock.mockReset();
    window.localStorage.clear();
  });

  afterEach(() => {
    vi.clearAllMocks();
  });

  it("renders all 5 block types, pre-selects defaults, handles horsie:// links, and opens image lightbox", async () => {
    getPageMock.mockResolvedValue(buildRichPage());
    render(<PageViewer pageId="pg-rich" spaceId="sp-eng" />);

    await screen.findByRole("heading", { name: "Q1 Launch Plan", level: 1 });

    // 1. Markdown + safe horsie:// link + XSS-safe rejected javascript: link + code block
    const pageLink = screen.getByRole("button", { name: "Related Page" });
    fireEvent.click(pageLink);
    expect(navigateMock).toHaveBeenCalledWith({
      kind: "page",
      pageId: "pg-other",
      spaceId: "sp-eng",
    });
    expect(screen.queryByRole("link", { name: "Unsafe" })).not.toBeInTheDocument();
    expect(screen.getByText("const ok = true;")).toBeInTheDocument();

    // 2. Callout
    expect(screen.getByText("Freeze window")).toBeInTheDocument();
    expect(screen.getByText("No schema migrations after Friday.")).toBeInTheDocument();

    // 3. Metrics
    expect(screen.getByText("Latency p99")).toBeInTheDocument();
    expect(screen.getByText("42ms")).toBeInTheDocument();
    expect(screen.getByText("-18% vs baseline")).toBeInTheDocument();

    // 4. Image + Lightbox (Esc closes)
    const imgBtn = screen.getByRole("button", { name: /Zoom image: Dashboard mockup/i });
    fireEvent.click(imgBtn);
    expect(screen.getByRole("dialog", { name: /Image preview/i })).toBeInTheDocument();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog", { name: /Image preview/i })).not.toBeInTheDocument();

    // 5. Choice with default pre-selected
    const gradualRadio = screen.getByRole("radio", { name: /Gradual 10%/i });
    expect(gradualRadio).toHaveAttribute("aria-checked", "true");
    const fullRadio = screen.getByRole("radio", { name: /Full 100%/i });
    expect(fullRadio).toHaveAttribute("aria-checked", "false");
  });

  it("validates required choices, jumps to missing section, submits serialized payload, and preserves draft on error", async () => {
    const page = buildRichPage();
    getPageMock.mockResolvedValue(page);
    submitPageMock.mockRejectedValueOnce(new Error("Network offline"));

    render(<PageViewer pageId="pg-rich" spaceId="sp-eng" />);
    await screen.findByRole("heading", { name: "Q1 Launch Plan", level: 1 });

    // Clicking Submit while required choices in section 2 are missing jumps to section 2 & shows inline errors
    fireEvent.click(screen.getByRole("button", { name: /Submit Responses/i }));

    await screen.findByRole("heading", { name: "Final Sign-Off" });
    expect(screen.getByText("Please choose Yes or No before submitting.")).toBeInTheDocument();
    expect(screen.getByText("Please enter a response before submitting.")).toBeInTheDocument();
    expect(submitPageMock).not.toHaveBeenCalled();

    // Fill Confirm & Text choices
    fireEvent.click(screen.getByRole("radio", { name: "Yes" }));
    const textarea = screen.getByRole("textbox", { name: "Launch notes" });
    fireEvent.change(textarea, { target: { value: "Approved for Tuesday" } });

    // First submit fails — user selections MUST NOT be wiped
    fireEvent.click(screen.getByRole("button", { name: /Submit Responses/i }));
    await screen.findByText("Network offline");
    expect(screen.getByRole("radio", { name: "Yes" })).toHaveAttribute("aria-checked", "true");
    expect(textarea).toHaveValue("Approved for Tuesday");

    // Second submit succeeds with canonical serialized payload
    const submittedPage: Page = {
      ...page,
      status: "Submitted",
      submittedAt: "2026-12-30T11:00:00Z",
      responses: [
        { blockId: "choice-confirm", response: { confirmed: true } },
        { blockId: "choice-multi", response: { selected: ["eng"] } },
        { blockId: "choice-single", response: { selected: ["gradual"] } },
        { blockId: "choice-text", response: { text: "Approved for Tuesday" } },
      ],
    };
    submitPageMock.mockResolvedValueOnce({
      page: submittedPage,
      notifiedSession: true,
    });

    fireEvent.click(screen.getByRole("button", { name: /Submit Responses/i }));

    await waitFor(() => {
      expect(submitPageMock).toHaveBeenLastCalledWith("pg-rich", {
        responses: [
          { blockId: "choice-confirm", response: { confirmed: true } },
          { blockId: "choice-multi", response: { selected: ["eng"] } },
          { blockId: "choice-single", response: { selected: ["gradual"] } },
          { blockId: "choice-text", response: { text: "Approved for Tuesday" } },
        ],
        notifySession: true,
      });
    });

    await screen.findByText("Responses submitted & sent to session");
    expect(screen.getByText("Submitted")).toBeInTheDocument();
  });

  it("opens Contextual Q&A drawer, preserves input on send error, and sends contextual prompt", async () => {
    getPageMock.mockResolvedValue(buildRichPage());
    getPageQaSessionViewMock.mockResolvedValue(buildQaSessionView());
    sendPageQaMessageMock.mockRejectedValueOnce(new Error("Session busy"));
    sendPageQaMessageMock.mockResolvedValueOnce({
      sessionId: "sess-42",
      messageId: "m-2",
      queued: false,
    });

    render(<PageViewer pageId="pg-rich" spaceId="sp-eng" />);
    await screen.findByRole("heading", { name: "Q1 Launch Plan", level: 1 });

    // Attach context via section's "Ask about section" button
    fireEvent.click(screen.getByRole("button", { name: /Ask about section/i }));

    await screen.findByText("I published the launch plan page.");
    expect(screen.getByText("Re: Overview & Metrics")).toBeInTheDocument();

    const input = screen.getByRole("textbox", {
      name: /Ask a follow-up question about this page/i,
    });
    fireEvent.change(input, { target: { value: "What is the rollback SLA?" } });
    fireEvent.click(screen.getByRole("button", { name: "Send" }));

    // Error shown, input NOT wiped
    await screen.findByText("Session busy");
    expect(input).toHaveValue("What is the rollback SLA?");

    // Retry succeeds
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() => {
      expect(sendPageQaMessageMock).toHaveBeenLastCalledWith(
        "sess-42",
        "[Re: Overview & Metrics]\nWhat is the rollback SLA?",
        expect.anything(),
      );
    });
    expect(input).toHaveValue("");
  });

  it("confirms before archiving, soft-archives and shows the Archived badge", async () => {
    archivePageMock.mockReset();
    deletePageMock.mockReset();
    navigateMock.mockReset();
    const page = buildRichPage();
    getPageMock.mockResolvedValue(page);
    archivePageMock.mockResolvedValue({ ...page, status: "Archived" });

    render(<PageViewer pageId="pg-rich" spaceId="sp-eng" />);
    await screen.findByRole("heading", { name: "Q1 Launch Plan", level: 1 });

    fireEvent.click(screen.getByRole("button", { name: /Archive/i }));
    expect(screen.getByRole("dialog", { name: /Archive this page\?/i })).toBeInTheDocument();

    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(archivePageMock).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: /Archive/i }));
    expect(screen.getByRole("dialog", { name: /Archive this page\?/i })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Archive Page" }));
    await waitFor(() => {
      expect(archivePageMock).toHaveBeenCalledWith("pg-rich", expect.anything());
    });
    expect(await screen.findByText("Archived")).toBeInTheDocument();
    expect(screen.getByText("Page archived")).toBeInTheDocument();
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /^Archive$/i })).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Reopen/i })).toBeInTheDocument();
    expect(deletePageMock).not.toHaveBeenCalled();
    expect(navigateMock).not.toHaveBeenCalled();
  });
});

describe("PageMarkdown inline formatting regression", () => {
  it("renders bold, italic, and strikethrough without hanging", () => {
    const { container } = render(
      <PageMarkdown
        content={[
          "**Step 1:** Activate perks",
          "",
          "See *note* and ~~old~~ values.",
        ].join("\n")}
      />,
    );

    const strong = container.querySelector("strong");
    expect(strong).not.toBeNull();
    expect(strong).toHaveTextContent("Step 1:");
    expect(screen.getByText(/Activate perks/)).toBeInTheDocument();

    const em = container.querySelector("em");
    expect(em).not.toBeNull();
    expect(em).toHaveTextContent("note");

    const del = container.querySelector("del");
    expect(del).not.toBeNull();
    expect(del).toHaveTextContent("old");
  });

  it("renders multiple bold spans in one line", () => {
    const { container } = render(
      <PageMarkdown content="**First** then **Second** and __Third__." />,
    );

    const strongs = Array.from(container.querySelectorAll("strong")).map(
      (el) => el.textContent,
    );
    expect(strongs).toEqual(["First", "Second", "Third"]);
  });

  it("renders nested bold with inline code and links", () => {
    const { container } = render(
      <PageMarkdown
        content="**[Google AI Ultra](https://example.com)** and **run `npm test` now**"
      />,
    );

    const link = screen.getByRole("link", { name: "Google AI Ultra" });
    expect(link).toHaveAttribute("href", "https://example.com");
    expect(link.closest("strong")).not.toBeNull();

    const code = container.querySelector("strong code");
    expect(code).not.toBeNull();
    expect(code).toHaveTextContent("npm test");
  });

  it("handles deeply nested formatting safely", () => {
    const { container } = render(
      <PageMarkdown
        content="__~~**nested bold strike**~~__ and ~~__*italic inside*__~~"
      />,
    );

    expect(container.querySelector("strong del strong")).toHaveTextContent(
      "nested bold strike",
    );
    expect(container.querySelector("del strong em")).toHaveTextContent(
      "italic inside",
    );
  });
});
