import { describe, expect, it } from "vitest";
import type { Issue, IssueLabel } from "../api/issues";
import {
  applyAutocompleteSuggestion,
  formatLabelToken,
  getAutocompleteContext,
  hasQueryToken,
  matchesParsedQuery,
  normalizeStatusValue,
  parseIssueQuery,
  toggleQueryToken,
  tokenizeQuery,
} from "../features/kanban/queryParser";

const L_UI: IssueLabel = {
  id: "l-ui",
  spaceId: "sp",
  name: "ui",
  color: "#c25ab8",
  description: "UI work",
  createdAt: "2026-01-01T00:00:00Z",
};

const L_BUG: IssueLabel = {
  id: "l-bug",
  spaceId: "sp",
  name: "bug",
  color: "#d73a4a",
  description: "",
  createdAt: "2026-01-01T00:00:00Z",
};

const L_MULTI: IssueLabel = {
  id: "l-multi",
  spaceId: "sp",
  name: "needs review",
  color: "#f9a03f",
  description: "Waiting on review",
  createdAt: "2026-01-01T00:00:00Z",
};

const L_PERF: IssueLabel = {
  id: "l-perf",
  spaceId: "sp",
  name: "perf",
  color: "#1d76db",
  description: "",
  createdAt: "2026-01-01T00:00:00Z",
};

function makeIssue(
  overrides: Partial<Issue> & { id: string; number: number; title: string },
): Issue {
  return {
    spaceId: "sp",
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

const SAMPLE_ISSUES: Issue[] = [
  makeIssue({
    id: "1",
    number: 1,
    title: "Fix drag flicker on Safari",
    description: "Drop indicator jumps on webkit",
    status: "Todo",
    labels: [L_UI, L_BUG],
  }),
  makeIssue({
    id: "2",
    number: 10,
    title: "Optimize SQLite query foo:bar",
    description: "Reduce board latency",
    status: "InProgress",
    labels: [L_PERF, L_MULTI],
  }),
  makeIssue({
    id: "3",
    number: 11,
    title: "Polish dark mode cards",
    description: "Check contrast for pills",
    status: "Review",
    labels: [L_UI],
  }),
  makeIssue({
    id: "4",
    number: 42,
    title: "Ship v1 release notes",
    description: "Final changelog",
    status: "Done",
    labels: [],
  }),
];

function matchIds(query: string): string[] {
  const parsed = parseIssueQuery(query);
  return SAMPLE_ISSUES.filter((iss) => matchesParsedQuery(iss, parsed)).map((iss) => iss.id);
}

describe("queryParser: tokenizer & status normalization", () => {
  it("tokenizes plain words, quoted phrases, quoted qualifier values, and unclosed quotes", () => {
    expect(tokenizeQuery('is:open "dark mode" label:"needs review"').map((t) => t.raw)).toEqual([
      "is:open",
      '"dark mode"',
      'label:"needs review"',
    ]);

    const unclosed = tokenizeQuery('label:"needs rev');
    expect(unclosed).toHaveLength(1);
    expect(unclosed[0].unquoted).toBe("label:needs rev");
  });

  it("normalizes status aliases case-insensitively", () => {
    expect(normalizeStatusValue("todo")).toBe("Todo");
    expect(normalizeStatusValue("TODO")).toBe("Todo");
    expect(normalizeStatusValue("in_progress")).toBe("InProgress");
    expect(normalizeStatusValue("in-progress")).toBe("InProgress");
    expect(normalizeStatusValue("inprogress")).toBe("InProgress");
    expect(normalizeStatusValue("In Progress")).toBe("InProgress");
    expect(normalizeStatusValue("review")).toBe("Review");
    expect(normalizeStatusValue("done")).toBe("Done");
    expect(normalizeStatusValue("unknown")).toBeNull();
  });
});

describe("queryParser: structured qualifiers & free text", () => {
  it("filters by is:open, is:closed, is:done (case-insensitive) and negation", () => {
    expect(matchIds("is:open")).toEqual(["1", "2", "3"]);
    expect(matchIds("IS:OPEN")).toEqual(["1", "2", "3"]);
    expect(matchIds("is:closed")).toEqual(["4"]);
    expect(matchIds("is:done")).toEqual(["4"]);
    expect(matchIds("-is:open")).toEqual(["4"]);
    expect(matchIds("-is:closed")).toEqual(["1", "2", "3"]);
    expect(matchIds("is:open is:closed")).toEqual([]);
  });

  it("filters by status:, aliases, -status:, and ORs multiple positive statuses", () => {
    expect(matchIds("status:todo")).toEqual(["1"]);
    expect(matchIds("status:in_progress")).toEqual(["2"]);
    expect(matchIds("status:in-progress")).toEqual(["2"]);
    expect(matchIds("status:inprogress")).toEqual(["2"]);
    expect(matchIds('status:"in progress"')).toEqual(["2"]);
    expect(matchIds("status:review")).toEqual(["3"]);
    expect(matchIds("status:done")).toEqual(["4"]);

    // Multiple positive status: tokens OR together
    expect(matchIds("status:todo status:review")).toEqual(["1", "3"]);
    // Negation excludes status
    expect(matchIds("-status:done")).toEqual(["1", "2", "3"]);
    expect(matchIds("is:open -status:review")).toEqual(["1", "2"]);
    // Positive status: intersects cleanly with is:open and -status:
    expect(matchIds("is:open status:todo status:done")).toEqual(["1"]);
    expect(matchIds("status:todo status:done -status:done")).toEqual(["1"]);
    expect(matchIds("is:closed status:todo")).toEqual([]);
  });

  it("filters by label:, quoted multi-word labels, -label:, and no:label", () => {
    expect(matchIds("label:ui")).toEqual(["1", "3"]);
    expect(matchIds("LABEL:UI")).toEqual(["1", "3"]);
    // Multiple positive label: tokens AND together
    expect(matchIds("label:ui label:bug")).toEqual(["1"]);
    expect(matchIds("label:ui label:perf")).toEqual([]);
    // Multi-word quoted label
    expect(matchIds('label:"needs review"')).toEqual(["2"]);
    expect(matchIds('label:"needs review" label:perf')).toEqual(["2"]);
    // Negated labels
    expect(matchIds("-label:ui")).toEqual(["2", "4"]);
    expect(matchIds('-label:"needs review" is:open')).toEqual(["1", "3"]);
    // no:label and -no:label
    expect(matchIds("no:label")).toEqual(["4"]);
    expect(matchIds("-no:label")).toEqual(["1", "2", "3"]);
  });

  it("matches #<N> by exact issue number without prefix collisions", () => {
    // #1 must match issue #1, NOT #10 or #11
    expect(matchIds("#1")).toEqual(["1"]);
    expect(matchIds("#10")).toEqual(["2"]);
    expect(matchIds("#42")).toEqual(["4"]);
    expect(matchIds("#999")).toEqual([]);
  });

  it("matches free-text words and quoted phrases ANDed across title, description, #number, and labels", () => {
    expect(matchIds("safari")).toEqual(["1"]);
    expect(matchIds("safari webkit")).toEqual(["1"]);
    expect(matchIds("safari sqlite")).toEqual([]);
    expect(matchIds('"dark mode"')).toEqual(["3"]);
    expect(matchIds('"mode dark"')).toEqual([]);
    expect(matchIds("10")).toEqual(["2"]);
    expect(matchIds("perf")).toEqual(["2"]);
  });

  it("falls back gracefully to literal text for unknown qualifiers and ignores incomplete qualifiers", () => {
    // Unknown qualifier foo:bar matches issue #2 whose title contains "foo:bar"
    expect(matchIds("foo:bar")).toEqual(["2"]);
    // Incomplete trailing qualifiers while typing do not wipe out the board
    expect(matchIds("label:")).toEqual(["1", "2", "3", "4"]);
    expect(matchIds("-label:")).toEqual(["1", "2", "3", "4"]);
    expect(matchIds("status:")).toEqual(["1", "2", "3", "4"]);
    expect(matchIds("is:")).toEqual(["1", "2", "3", "4"]);
    expect(matchIds("no:")).toEqual(["1", "2", "3", "4"]);
    expect(matchIds("is:open label:")).toEqual(["1", "2", "3"]);
  });
});

describe("queryParser: token helpers & autocomplete", () => {
  const spaceLabels = [L_UI, L_BUG, L_MULTI, L_PERF];

  it("formats single-word and multi-word label tokens with automatic quoting", () => {
    expect(formatLabelToken("bug")).toBe("label:bug");
    expect(formatLabelToken("bug", true)).toBe("-label:bug");
    expect(formatLabelToken("needs review")).toBe('label:"needs review"');
    expect(formatLabelToken("needs review", true)).toBe('-label:"needs review"');
  });

  it("toggles standalone tokens cleanly", () => {
    expect(hasQueryToken("is:open label:bug", "is:open")).toBe(true);
    expect(hasQueryToken("label:bug", "is:open")).toBe(false);
    expect(toggleQueryToken("", "is:open")).toBe("is:open");
    expect(toggleQueryToken("label:bug", "is:open")).toBe("label:bug is:open");
    expect(toggleQueryToken("is:open label:bug", "is:open")).toBe("label:bug");
    expect(toggleQueryToken("label:bug is:open", "is:open")).toBe("label:bug");
    expect(toggleQueryToken("is:open label:bug is:open", "is:open")).toBe("label:bug");
    expect(toggleQueryToken("is:open IS:OPEN", "is:open")).toBe("");
  });

  it("suggests top-level qualifiers on empty input or qualifier prefix", () => {
    const emptyCtx = getAutocompleteContext("", 0, spaceLabels);
    expect(emptyCtx.mode).toBe("qualifier");
    expect(emptyCtx.suggestions.map((s) => s.display)).toEqual([
      "is:open",
      "is:closed",
      "status:",
      "-status:",
      "label:",
      "-label:",
      "no:label",
    ]);

    const prefixCtx = getAutocompleteContext("-la", 3, spaceLabels);
    expect(prefixCtx.suggestions.map((s) => s.display)).toEqual(["-label:"]);

    // Unrelated plain text yields no qualifier suggestions
    const plainCtx = getAutocompleteContext("flicker", 7, spaceLabels);
    expect(plainCtx.suggestions).toEqual([]);
  });

  it("suggests statuses for status: and -status:", () => {
    const ctx = getAutocompleteContext("status:in", 9, spaceLabels);
    expect(ctx.mode).toBe("status_value");
    expect(ctx.suggestions.map((s) => s.insertText)).toEqual(["status:in_progress "]);
    expect(ctx.suggestions[0].dotColor).toBe("#2563eb");

    const negCtx = getAutocompleteContext("-status:", 8, spaceLabels);
    expect(negCtx.mode).toBe("status_value");
    expect(negCtx.suggestions.map((s) => s.insertText)).toEqual([
      "-status:todo ",
      "-status:in_progress ",
      "-status:review ",
      "-status:done ",
    ]);
  });

  it("suggests space labels with color dots and quotes multi-word labels on insert", () => {
    const ctx = getAutocompleteContext("label:nee", 9, spaceLabels);
    expect(ctx.mode).toBe("label_value");
    expect(ctx.suggestions).toHaveLength(1);
    expect(ctx.suggestions[0]).toMatchObject({
      display: "needs review",
      insertText: 'label:"needs review" ',
      dotColor: "#f9a03f",
    });

    const negCtx = getAutocompleteContext("-label:", 7, spaceLabels);
    expect(negCtx.suggestions.map((s) => s.display)).toEqual([
      "bug",
      "needs review",
      "perf",
      "ui",
    ]);
  });

  it("replaces only the active token at cursor without doubling spaces", () => {
    const res = applyAutocompleteSuggestion("is:open label:b status:todo", 8, 15, "label:bug ");
    expect(res.nextValue).toBe("is:open label:bug status:todo");
    expect(res.nextCursor).toBe(18);
  });
});
