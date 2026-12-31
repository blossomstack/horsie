import { describe, expect, it, vi } from "vitest";
import { HorsieApiClient, type Space } from "../api";
import {
  archivePage,
  deletePage,
  getPage,
  reopenPage,
  savePageResponses,
  sendPageQaMessage,
  submitPage,
  type Page,
} from "../api/pages";
import {
  buildInitialDraft,
  countPageChoices,
  formatQaContextPrompt,
  isSafePageAssetUrl,
  mergeLivePageUpdate,
  parseSafeLinkTarget,
  serializeDraftResponses,
  validateRequiredChoices,
} from "../features/pages/pageUtils";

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
];

function makeSamplePage(overrides: Partial<Page> = {}): Page {
  return {
    id: "pg-1",
    spaceId: "sp-eng",
    sessionId: "sess-1",
    title: "Architecture RFC",
    summary: "Compare rollout options",
    status: "Open",
    version: 1,
    sections: [
      {
        id: "sec-1",
        title: "Overview",
        blocks: [
          {
            type: "Choice",
            value: {
              id: "c-single",
              title: "Deployment strategy",
              kind: "Single",
              options: [
                { id: "canary", label: "Canary", default: true },
                { id: "bluegreen", label: "Blue/Green", default: false },
              ],
              allowNote: true,
              required: true,
            },
          },
          {
            type: "Choice",
            value: {
              id: "c-multi",
              title: "Target regions",
              kind: "Multi",
              options: [
                { id: "us", label: "US", default: true },
                { id: "eu", label: "EU", default: true },
                { id: "ap", label: "AP", default: false },
              ],
              allowNote: false,
              required: false,
            },
          },
        ],
      },
      {
        id: "sec-2",
        title: "Sign-off",
        blocks: [
          {
            type: "Choice",
            value: {
              id: "c-confirm",
              title: "Approve rollout?",
              kind: "Confirm",
              options: [],
              allowNote: true,
              required: true,
            },
          },
          {
            type: "Choice",
            value: {
              id: "c-text",
              title: "Release notes",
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

describe("pageUtils — draft defaults, validation & serialization", () => {
  it("pre-selects default options when no saved response exists on Open pages", () => {
    const page = makeSamplePage();
    const draft = buildInitialDraft(page);

    expect(draft["c-single"]?.selected).toEqual(["canary"]);
    expect(draft["c-multi"]?.selected).toEqual(["us", "eu"]);
    expect(draft["c-confirm"]).toBeUndefined();
    expect(draft["c-text"]).toBeUndefined();
  });

  it("preserves existing saved responses instead of overwriting with defaults", () => {
    const page = makeSamplePage({
      responses: [
        { blockId: "c-single", response: { selected: ["bluegreen"], note: "Safer" } },
      ],
    });
    const draft = buildInitialDraft(page);

    expect(draft["c-single"]).toEqual({ selected: ["bluegreen"], note: "Safer" });
    expect(draft["c-multi"]?.selected).toEqual(["us", "eu"]);
  });

  it("does not pre-select defaults on Submitted pages", () => {
    const page = makeSamplePage({ status: "Submitted", responses: [] });
    const draft = buildInitialDraft(page);
    expect(Object.keys(draft)).toHaveLength(0);
  });

  it("validates required choices and identifies the first missing section & block", () => {
    const page = makeSamplePage();
    const draft = buildInitialDraft(page);

    const res = validateRequiredChoices(page, draft);
    expect(res.valid).toBe(false);
    expect(res.missingCount).toBe(2);
    expect(res.firstMissingSectionIndex).toBe(1);
    expect(res.firstMissingBlockId).toBe("c-confirm");
    expect(res.missingByBlockId["c-single"]).toBeUndefined();
    expect(res.missingByBlockId["c-confirm"]).toBeTruthy();
    expect(res.missingByBlockId["c-text"]).toBeTruthy();

    // Fill remaining required fields
    draft["c-confirm"] = { confirmed: true };
    draft["c-text"] = { text: "Ready to ship" };
    const validRes = validateRequiredChoices(page, draft);
    expect(validRes.valid).toBe(true);
    expect(validRes.missingCount).toBe(0);
  });

  it("serializes responses deterministically and enforces server schema hygiene", () => {
    const page = makeSamplePage();
    const entries = serializeDraftResponses(page, {
      "unknown-block": { text: "ignore me" },
      "c-text": { text: "Ship it", selected: ["should-be-stripped"] },
      "c-confirm": { confirmed: false, selected: ["invalid"], note: "  Hold off  " },
      "c-single": { selected: ["bluegreen", "canary", "bogus"], note: "   " },
      "c-multi": { selected: ["eu", "bogus", "eu", "us"] },
    });

    expect(entries).toEqual([
      {
        blockId: "c-confirm",
        response: { confirmed: false, note: "Hold off" },
      },
      {
        blockId: "c-multi",
        response: { selected: ["eu", "us"] },
      },
      {
        blockId: "c-single",
        response: { selected: ["bluegreen"] },
      },
      {
        blockId: "c-text",
        response: { text: "Ship it" },
      },
    ]);
  });

  it("counts page choice progress accurately", () => {
    const page = makeSamplePage();
    const draft = buildInitialDraft(page);
    const counts = countPageChoices(page, draft);

    expect(counts).toEqual({
      answered: 2,
      total: 4,
      requiredTotal: 3,
      requiredMissing: 2,
    });
  });

  it("preserves unsaved local draft edits across live SSE page updates", () => {
    const updated = makeSamplePage({
      version: 2,
      responses: [{ blockId: "c-single", response: { selected: ["canary"] } }],
    });

    const merged = mergeLivePageUpdate(
      updated,
      {
        "c-single": { selected: ["bluegreen"] },
        "removed-block": { text: "gone" },
      },
      true,
    );

    expect(merged.dirty).toBe(true);
    expect(merged.draft["c-single"]).toEqual({ selected: ["bluegreen"] });
    expect(merged.draft["removed-block"]).toBeUndefined();
  });
});

describe("pageUtils — security & deep links", () => {
  it("validates hosted page asset URLs strictly", () => {
    expect(isSafePageAssetUrl("/api/v1/pages/pg-1/assets/asset_01.png")).toBe(true);
    expect(isSafePageAssetUrl("/api/v1/pages/../secrets/assets/a1")).toBe(false);
    expect(isSafePageAssetUrl("/api/v1/pages/pg-1/assets/a1?x=1")).toBe(false);
    expect(isSafePageAssetUrl("https://evil.example/img.png")).toBe(false);
    expect(isSafePageAssetUrl("javascript:alert(1)")).toBe(false);
  });

  it("parses safe horsie:// deep links and blocks unsafe schemes", () => {
    expect(parseSafeLinkTarget("horsie://page/pg-99", SPACES, "sp-eng")).toEqual({
      kind: "route",
      route: { kind: "page", pageId: "pg-99", spaceId: "sp-eng" },
    });
    expect(parseSafeLinkTarget("horsie://issue/Engineering/42", SPACES)).toEqual({
      kind: "route",
      route: { kind: "issues", spaceId: "sp-eng", issueId: "42" },
    });
    expect(parseSafeLinkTarget("ti://session/s-1", SPACES, "sp-eng")).toEqual({
      kind: "route",
      route: { kind: "session", spaceId: "sp-eng", sessionId: "s-1" },
    });
    expect(parseSafeLinkTarget("https://example.com/docs", SPACES)).toEqual({
      kind: "external",
      url: "https://example.com/docs",
    });
    expect(parseSafeLinkTarget("javascript:alert(1)", SPACES)).toBeNull();
    expect(parseSafeLinkTarget("data:text/html,<h1>x</h1>", SPACES)).toBeNull();
  });

  it("formats contextual Q&A prompts cleanly", () => {
    expect(formatQaContextPrompt(null, "  Why canary? ")).toBe("Why canary?");
    expect(formatQaContextPrompt("Overview · Deployment", "Why canary?")).toBe(
      "[Re: Overview · Deployment]\nWhy canary?",
    );
  });
});

describe("api/pages REST helpers", () => {
  it("calls canonical camelCase endpoints for page operations", async () => {
    const fetchMock = vi.fn().mockImplementation(
      async () =>
        new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
    );
    const client = new HorsieApiClient({ fetchImpl: fetchMock });

    await getPage("pg-1", client);
    await savePageResponses("pg-1", [{ blockId: "c1", response: { confirmed: true } }], client);
    await submitPage(
      "pg-1",
      { responses: [{ blockId: "c1", response: { confirmed: true } }], notifySession: true },
      client,
    );
    await reopenPage("pg-1", client);
    await archivePage("pg-1", client);
    await deletePage("pg-1", client);
    await sendPageQaMessage("sess-1", "[Re: Overview]\nQuestion?", client);

    const calls = fetchMock.mock.calls.map(([url, init]) => ({
      url,
      method: (init as RequestInit | undefined)?.method ?? "GET",
      body: (init as RequestInit | undefined)?.body,
    }));

    expect(calls[0]).toMatchObject({ url: "/api/v1/pages/pg-1", method: "GET" });
    expect(calls[1]).toMatchObject({
      url: "/api/v1/pages/pg-1/responses",
      method: "PUT",
      body: JSON.stringify({ responses: [{ blockId: "c1", response: { confirmed: true } }] }),
    });
    expect(calls[2]).toMatchObject({
      url: "/api/v1/pages/pg-1/submit",
      method: "POST",
      body: JSON.stringify({
        responses: [{ blockId: "c1", response: { confirmed: true } }],
        notifySession: true,
      }),
    });
    expect(calls[3]).toMatchObject({ url: "/api/v1/pages/pg-1/reopen", method: "POST" });
    expect(calls[4]).toMatchObject({ url: "/api/v1/pages/pg-1/archive", method: "POST" });
    expect(calls[5]).toMatchObject({ url: "/api/v1/pages/pg-1", method: "DELETE" });
    expect(calls[6]).toMatchObject({
      url: "/api/v1/sessions/sess-1/messages",
      method: "POST",
      body: JSON.stringify({ text: "[Re: Overview]\nQuestion?" }),
    });
  });
});
