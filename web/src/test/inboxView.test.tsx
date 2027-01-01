import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import {
  HorsieApiClient,
  HorsieEventStream,
  type SseListener,
  type SseStreamEvent,
  type UserInboxItem,
} from "../api";
import { InboxView } from "../features/inbox/InboxView";
import { AppStoreProvider, RouterProvider } from "../state";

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
    for (const l of this.testListeners) l(msg);
  }
}

function base(overrides: Partial<UserInboxItem>): UserInboxItem {
  return {
    id: "it",
    spaceId: "sp-dev",
    spaceName: "HorsieDev",
    title: "Item",
    summary: "",
    kind: "Decision",
    urgency: "Normal",
    status: "Open",
    createdAt: "2027-01-01T10:00:00Z",
    updatedAt: "2027-01-01T10:00:00Z",
    itemType: "Question",
    questions: [],
    answers: [],
    ...overrides,
  };
}

const FYI = base({
  id: "fyi-1",
  title: "Deployed v1.2",
  summary: "Rolled out to **all** hosts.",
  itemType: "Fyi",
  kind: "Action",
});

const MULTI = base({
  id: "q-1",
  title: "Matrical: 2 decisions",
  questions: [
    {
      id: "db",
      prompt: "Database?",
      multi: false,
      allowOther: false,
      defaultOptionIds: ["pg"],
      options: [
        { id: "pg", label: "Postgres" },
        { id: "sqlite", label: "SQLite", description: "single file" },
      ],
    },
    {
      id: "targets",
      prompt: "Targets?",
      multi: true,
      allowOther: true,
      options: [
        { id: "mac", label: "macOS" },
        { id: "win", label: "Windows" },
        { id: "linux", label: "Linux" },
      ],
    },
  ],
});

const APPROVAL = base({
  id: "ap-1",
  title: "Approve bash",
  kind: "Approval",
  dedupKey: "approval:req-1",
  pendingApproval: {
    id: "req-1",
    sessionId: "s-1",
    toolCallId: "tc-1",
    toolName: "bash",
    arguments: { command: "rm -rf build" },
    reason: "Destructive",
    source: "Rule",
  },
  questions: [
    {
      id: "decision",
      prompt: "Allow bash?",
      multi: false,
      allowOther: false,
      options: [
        { id: "allow_once", label: "Allow once" },
        { id: "allow_session", label: "Allow for session" },
        { id: "deny", label: "Deny" },
      ],
    },
  ],
});

const LEGACY = base({
  id: "lg-1",
  title: "Review the PR",
  kind: "Review",
  legacy: true,
  questions: [
    {
      id: "status",
      prompt: "Is this done?",
      multi: false,
      allowOther: false,
      options: [
        { id: "done", label: "Done" },
        { id: "not_now", label: "Not now" },
      ],
    },
  ],
});

interface Call {
  url: string;
  method: string;
  body: unknown;
}

function setup(
  items: UserInboxItem[],
  respond?: (call: Call) => Response | undefined,
) {
  const calls: Call[] = [];
  let listCount = 0;
  const json = (data: unknown, status = 200) =>
    new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });
  const fetchMock = vi.fn<typeof fetch>(async (input, init) => {
    const url = String(input);
    const method = (init?.method ?? "GET").toUpperCase();
    const body = init?.body ? JSON.parse(String(init.body)) : undefined;
    const call = { url, method, body };
    if (url.endsWith("/api/v1/auth/status")) return json({ authRequired: false, authenticated: true });
    if (url.endsWith("/api/v1/spaces"))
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
    if (url.endsWith("/api/v1/bots")) return json({ bots: [] });
    if (url.endsWith("/api/v1/sessions")) return json({ sessions: [] });
    if (url.includes("/api/v1/user-inbox") && method === "GET") {
      listCount += 1;
      return json({ openCount: items.length, items });
    }
    calls.push(call);
    const custom = respond?.(call);
    if (custom) return custom;
    const id = decodeURIComponent(url.split("/user-inbox/")[1]?.split("/")[0] ?? "");
    const item = items.find((i) => i.id === id);
    return json({ ...item, status: "Done" });
  });
  const client = new HorsieApiClient({ fetchImpl: fetchMock });
  const stream = new TestEventStream();
  render(
    <RouterProvider initialRoute={{ kind: "inbox" }}>
      <AppStoreProvider client={client} stream={stream}>
        <InboxView />
      </AppStoreProvider>
    </RouterProvider>,
  );
  return { calls, listCount: () => listCount, stream };
}

describe("InboxView v2", () => {
  it("renders an FYI card with markdown and acknowledges with Got it", async () => {
    const { calls } = setup([FYI]);
    const card = await screen.findByTestId("inbox-item-fyi-1");
    expect(within(card).getByText("all").tagName).toBe("STRONG");
    expect(within(card).getByText("FYI")).toBeInTheDocument();
    fireEvent.click(within(card).getByRole("button", { name: /got it/i }));
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0].url).toContain("/user-inbox/fyi-1/acknowledge");
    expect(calls[0].method).toBe("POST");
    // Done items leave the Open tab.
    await waitFor(() => expect(screen.queryByTestId("inbox-item-fyi-1")).toBeNull());
  });

  it("preselects defaults, gates Submit until every question is answered, and sends all answers + note", async () => {
    const { calls } = setup([MULTI]);
    const card = await screen.findByTestId("inbox-item-q-1");
    expect(within(card).getByRole("radio", { name: /postgres/i })).toHaveAttribute("aria-checked", "true");
    const submit = within(card).getByRole("button", { name: /^submit$/i });
    expect(submit).toBeDisabled();

    fireEvent.click(within(card).getByRole("checkbox", { name: /macos/i }));
    fireEvent.click(within(card).getByRole("checkbox", { name: /linux/i }));
    fireEvent.click(within(card).getByRole("button", { name: /other/i }));
    fireEvent.change(within(card).getByLabelText(/other answer for targets/i), {
      target: { value: "FreeBSD later" },
    });
    fireEvent.click(within(card).getByRole("button", { name: /add note/i }));
    fireEvent.change(within(card).getByLabelText(/^note$/i), { target: { value: "ship it" } });
    expect(submit).toBeEnabled();
    fireEvent.click(submit);

    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0].url).toContain("/user-inbox/q-1/answer");
    expect(calls[0].body).toEqual({
      answers: [
        { questionId: "db", optionIds: ["pg"] },
        { questionId: "targets", optionIds: ["mac", "linux"], otherText: "FreeBSD later" },
      ],
      note: "ship it",
    });
  });

  it("saves progress per question and collapses the saved answer", async () => {
    const { calls } = setup([MULTI], (call) => {
      if (call.url.endsWith("/answer")) {
        return new Response(
          JSON.stringify({
            ...MULTI,
            answers: [{ questionId: "db", optionIds: ["pg"], optionLabels: ["Postgres"] }],
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      return undefined;
    });
    const card = await screen.findByTestId("inbox-item-q-1");
    fireEvent.click(within(card).getByRole("button", { name: /save progress/i }));
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0].body).toEqual({ answers: [{ questionId: "db", optionIds: ["pg"] }] });
    const answered = await within(card).findByTestId("answered-q-1-db");
    expect(answered).toHaveTextContent("Postgres");
    expect(within(card).queryByRole("radio", { name: /postgres/i })).toBeNull();
  });

  it("supports 1–6 to pick options in the focused question and Enter to submit", async () => {
    const { calls } = setup([MULTI]);
    const card = await screen.findByTestId("inbox-item-q-1");
    const form = within(card).getByTestId("question-form-q-1");
    // Focus moves into the Targets question, then 2 = Windows.
    fireEvent.focus(within(card).getByRole("checkbox", { name: /macos/i }));
    fireEvent.keyDown(form, { key: "2" });
    expect(within(card).getByRole("checkbox", { name: /windows/i })).toHaveAttribute("aria-checked", "true");
    fireEvent.keyDown(form, { key: "Enter" });
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0].body).toEqual({
      answers: [
        { questionId: "db", optionIds: ["pg"] },
        { questionId: "targets", optionIds: ["win"] },
      ],
    });
  });

  it("answers an approval from the inbox with Deny + reason", async () => {
    const { calls } = setup([APPROVAL]);
    const card = await screen.findByTestId("inbox-item-ap-1");
    expect(within(card).getByText("$ rm -rf build")).toBeInTheDocument();
    // Deny first asks for an (optional) reason; nothing is sent yet.
    fireEvent.click(within(card).getByRole("button", { name: /deny/i }));
    expect(calls).toHaveLength(0);
    fireEvent.change(within(card).getByLabelText(/reason for denying/i), {
      target: { value: "use staging" },
    });
    fireEvent.click(within(card).getByRole("button", { name: /confirm deny/i }));
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0].url).toContain("/user-inbox/ap-1/answer");
    expect(calls[0].body).toEqual({
      answers: [{ questionId: "decision", optionIds: ["deny"] }],
      note: "use staging",
    });
  });

  it("allows an approval from the inbox with one click (and key 2 = Allow for session)", async () => {
    const { calls } = setup([APPROVAL, { ...APPROVAL, id: "ap-2", dedupKey: "approval:req-2" }]);
    const card = await screen.findByTestId("inbox-item-ap-1");
    expect(within(card).queryByRole("button", { name: /^submit$/i })).toBeNull();
    fireEvent.click(within(card).getByRole("button", { name: /allow once/i }));
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0].body).toEqual({ answers: [{ questionId: "decision", optionIds: ["allow_once"] }] });

    const second = await screen.findByTestId("inbox-item-ap-2");
    fireEvent.keyDown(within(second).getByTestId("question-form-ap-2"), { key: "2" });
    await waitFor(() => expect(calls).toHaveLength(2));
    expect(calls[1].body).toEqual({ answers: [{ questionId: "decision", optionIds: ["allow_session"] }] });
  });

  it("answers a lone single-select ask_user question on click", async () => {
    const ASK1 = base({
      id: "ask-one",
      title: "Pick a color",
      dedupKey: "question:q1",
      questions: [
        {
          id: "answer",
          prompt: "Which color?",
          multi: false,
          allowOther: false,
          options: [
            { id: "red", label: "Red" },
            { id: "blue", label: "Blue" },
          ],
        },
      ],
    });
    const { calls } = setup([ASK1]);
    const card = await screen.findByTestId("inbox-item-ask-one");
    expect(within(card).queryByRole("button", { name: /^submit$/i })).toBeNull();
    fireEvent.click(within(card).getByRole("button", { name: /^blue/i }));
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0].body).toEqual({ answers: [{ questionId: "answer", optionIds: ["blue"] }] });
  });

  it("Enter on a focused, unselected chip selects it before anything is sent", async () => {
    const { calls } = setup([MULTI]);
    const card = await screen.findByTestId("inbox-item-q-1");
    // Postgres is the default; Tab to SQLite and press Enter: SQLite is selected, and
    // nothing is sent because "Targets?" is still unanswered.
    const sqlite = within(card).getByRole("radio", { name: /sqlite/i });
    sqlite.focus();
    fireEvent.keyDown(sqlite, { key: "Enter" });
    expect(sqlite).toHaveAttribute("aria-checked", "true");
    expect(within(card).getByRole("radio", { name: /postgres/i })).toHaveAttribute("aria-checked", "false");
    expect(calls).toHaveLength(0);

    // Enter on an unchecked multi-select chip only checks it.
    const mac = within(card).getByRole("checkbox", { name: /macos/i });
    fireEvent.keyDown(mac, { key: "Enter" });
    expect(mac).toHaveAttribute("aria-checked", "true");
    expect(calls).toHaveLength(0);

    // Now complete: Enter on the unselected Postgres chip selects it and sends Postgres.
    const pg = within(card).getByRole("radio", { name: /postgres/i });
    fireEvent.keyDown(pg, { key: "Enter" });
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0].body).toEqual({
      answers: [
        { questionId: "db", optionIds: ["pg"] },
        { questionId: "targets", optionIds: ["mac"] },
      ],
    });
  });

  it("multi-select: Enter on an unchecked chip only checks it; a second Enter sends", async () => {
    const { calls } = setup([MULTI]);
    const card = await screen.findByTestId("inbox-item-q-1");
    // db has its default (Postgres), so only Targets is open.
    const win = within(card).getByRole("checkbox", { name: /windows/i });
    fireEvent.keyDown(win, { key: "Enter" });
    expect(win).toHaveAttribute("aria-checked", "true");
    expect(calls).toHaveLength(0);
    fireEvent.keyDown(win, { key: "Enter" });
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0].body).toEqual({
      answers: [
        { questionId: "db", optionIds: ["pg"] },
        { questionId: "targets", optionIds: ["win"] },
      ],
    });
  });

  it("multi-question items keep Submit: choosing options never sends on its own", async () => {
    const { calls } = setup([MULTI]);
    const card = await screen.findByTestId("inbox-item-q-1");
    fireEvent.click(within(card).getByRole("radio", { name: /sqlite/i }));
    fireEvent.click(within(card).getByRole("checkbox", { name: /linux/i }));
    fireEvent.keyDown(within(card).getByTestId("question-form-q-1"), { key: "1" });
    expect(calls).toHaveLength(0);
    const submit = within(card).getByRole("button", { name: /^submit$/i });
    expect(submit).toBeEnabled();
    // Double-clicking Submit sends once.
    fireEvent.click(submit);
    fireEvent.click(submit);
    await waitFor(() => expect(calls).toHaveLength(1));
    await new Promise((r) => setTimeout(r, 20));
    expect(calls).toHaveLength(1);
  });

  it("a re-posted item with changed questions gets a fresh, answerable form", async () => {
    const items = [MULTI];
    const { calls, stream } = setup(items);
    const card = await screen.findByTestId("inbox-item-q-1");
    fireEvent.click(within(card).getByRole("checkbox", { name: /macos/i }));

    // The bot re-posts with a reworded prompt and a new question id.
    items[0] = {
      ...MULTI,
      questions: [
        { ...MULTI.questions![0], prompt: "Which database?" },
        {
          id: "region",
          prompt: "Region?",
          multi: false,
          allowOther: false,
          options: [
            { id: "eu", label: "EU" },
            { id: "us", label: "US" },
          ],
        },
      ],
    };
    act(() => stream.push({ kind: "resync", reason: "reconnect" }));
    const fresh = await screen.findByText("Which database?");
    const freshCard = fresh.closest("article") as HTMLElement;
    const submit = within(freshCard).getByRole("button", { name: /^submit$/i });
    expect(submit).toBeDisabled();
    fireEvent.click(within(freshCard).getByRole("radio", { name: /^us/i }));
    expect(submit).toBeEnabled();
    fireEvent.click(submit);
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0].body).toEqual({
      answers: [
        { questionId: "db", optionIds: ["pg"] },
        { questionId: "region", optionIds: ["us"] },
      ],
    });
  });

  it("shows 'Already answered elsewhere' on a 409 and refreshes", async () => {
    const { calls, listCount } = setup([APPROVAL], () =>
      new Response(JSON.stringify({ code: "conflict", message: "no longer pending" }), {
        status: 409,
        headers: { "Content-Type": "application/json" },
      }),
    );
    const card = await screen.findByTestId("inbox-item-ap-1");
    const before = listCount();
    fireEvent.click(within(card).getByRole("button", { name: /allow once/i }));
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(await screen.findByTestId("inbox-notice")).toHaveTextContent(/already answered elsewhere/i);
    await waitFor(() => expect(listCount()).toBeGreaterThan(before));
  });

  it("renders legacy items as Done / Not now", async () => {
    const { calls } = setup([LEGACY]);
    const card = await screen.findByTestId("inbox-item-lg-1");
    expect(within(card).queryByRole("button", { name: /dismiss/i })).toBeNull();
    fireEvent.click(within(card).getByRole("button", { name: /not now/i }));
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0].body).toEqual({ answers: [{ questionId: "status", optionIds: ["not_now"] }] });
  });

  it("shows resolved answers collapsed with the note", async () => {
    setup([
      {
        ...MULTI,
        status: "Done",
        resolutionNote: "ship it",
        answers: [
          { questionId: "db", optionIds: ["pg"], optionLabels: ["Postgres"] },
          { questionId: "targets", optionIds: ["mac"], optionLabels: ["macOS"], otherText: "BSD" },
        ],
      },
    ]);
    fireEvent.click(await screen.findByRole("tab", { name: /done/i }));
    const card = await screen.findByTestId("inbox-item-q-1");
    expect(card).toHaveTextContent("Postgres");
    expect(card).toHaveTextContent("macOS, Other: BSD");
    expect(card).toHaveTextContent("ship it");
    expect(within(card).getByRole("button", { name: /reopen/i })).toBeInTheDocument();
  });

  it("declines an ask_user item from the inbox through the session question endpoint", async () => {
    const ASK = base({
      id: "ask-1",
      title: "Question from agent",
      dedupKey: "question:q-req",
      pendingQuestion: {
        id: "q-req",
        sessionId: "s-1",
        toolCallId: "tc",
        prompt: "Which color?",
        options: [{ id: "red", label: "Red" }],
        allowMultiple: false,
        allowFreeform: true,
      },
      questions: [
        {
          id: "answer",
          prompt: "Which color?",
          multi: false,
          allowOther: true,
          options: [{ id: "red", label: "Red" }],
        },
      ],
    });
    const { calls } = setup([ASK], (call) =>
      call.url.includes("/questions/")
        ? new Response(JSON.stringify({ delivered: true }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          })
        : undefined,
    );
    const card = await screen.findByTestId("inbox-item-ask-1");
    expect(within(card).queryByRole("button", { name: /dismiss/i })).toBeNull();
    fireEvent.click(within(card).getByRole("button", { name: /decline/i }));
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0].url).toContain("/api/v1/questions/q-req/answer");
    expect(calls[0].body).toEqual({ selectedOptions: [], declined: true });
  });

  it("collapsing Other… discards its text", async () => {
    const { calls } = setup([MULTI]);
    const card = await screen.findByTestId("inbox-item-q-1");
    fireEvent.click(within(card).getByRole("checkbox", { name: /macos/i }));
    const other = within(card).getByRole("button", { name: /other/i });
    fireEvent.click(other);
    fireEvent.change(within(card).getByLabelText(/other answer for targets/i), {
      target: { value: "FreeBSD" },
    });
    fireEvent.click(other);
    fireEvent.click(within(card).getByRole("button", { name: /^submit$/i }));
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0].body).toEqual({
      answers: [
        { questionId: "db", optionIds: ["pg"] },
        { questionId: "targets", optionIds: ["mac"] },
      ],
    });
  });

  it("shows the empty state", async () => {
    setup([]);
    expect(await screen.findByText("All caught up")).toBeInTheDocument();
  });
});
