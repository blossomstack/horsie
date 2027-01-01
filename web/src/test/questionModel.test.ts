import { describe, expect, it } from "vitest";
import { ApiError, type UserInboxItem, type UserInboxQuestion } from "../api";
import {
  activeQuestionId,
  answerInputs,
  answerSummary,
  approvalDecisionFromAnswer,
  canSavePartial,
  draftFromAnswer,
  errorMessage,
  initialDrafts,
  isComplete,
  pickByNumber,
  promptKind,
  toggleOption,
} from "../features/inbox/questionModel";

const single: UserInboxQuestion = {
  id: "db",
  prompt: "Database?",
  multi: false,
  allowOther: false,
  defaultOptionIds: ["pg", "sqlite"],
  options: [
    { id: "pg", label: "Postgres" },
    { id: "sqlite", label: "SQLite" },
  ],
};
const multi: UserInboxQuestion = {
  id: "t",
  prompt: "Targets?",
  multi: true,
  allowOther: true,
  options: [
    { id: "mac", label: "macOS" },
    { id: "linux", label: "Linux" },
  ],
};
const freeText: UserInboxQuestion = { id: "f", prompt: "Why?", multi: false, allowOther: true, options: [] };

function item(overrides: Partial<UserInboxItem>): UserInboxItem {
  return {
    id: "i",
    spaceId: "s",
    title: "t",
    summary: "",
    kind: "Decision",
    urgency: "Normal",
    status: "Open",
    createdAt: "",
    updatedAt: "",
    ...overrides,
  };
}

describe("questionModel", () => {
  it("classifies items", () => {
    expect(promptKind(item({}))).toBe("preV2");
    expect(promptKind(item({ itemType: "Fyi" }))).toBe("fyi");
    expect(promptKind(item({ itemType: "Question", legacy: true }))).toBe("legacy");
    expect(promptKind(item({ itemType: "Question", dedupKey: "approval:x" }))).toBe("approval");
    expect(promptKind(item({ itemType: "Question", dedupKey: "question:x" }))).toBe("askUser");
    expect(promptKind(item({ itemType: "Question" }))).toBe("question");
  });

  it("preselects at most one default for single-select and opens free text when there are no options", () => {
    const drafts = initialDrafts([single, multi, freeText], []);
    expect(drafts.db.optionIds).toEqual(["pg"]);
    expect(drafts.t.optionIds).toEqual([]);
    expect(drafts.f.otherOpen).toBe(true);
  });

  it("skips drafts for saved answers and counts them toward completeness", () => {
    const answers = [{ questionId: "db", optionIds: ["pg"], optionLabels: ["Postgres"] }];
    const drafts = initialDrafts([single, multi], answers);
    expect(drafts.db).toBeUndefined();
    expect(isComplete([single, multi], answers, drafts)).toBe(false);
    const next = { ...drafts, t: toggleOption(multi, drafts.t, "mac") };
    expect(isComplete([single, multi], answers, next)).toBe(true);
    expect(answerInputs([single, multi], next)).toEqual([{ questionId: "t", optionIds: ["mac"] }]);
  });

  it("toggles single as radio-with-clear and multi as checkboxes", () => {
    const d = initialDrafts([single], [])["db"];
    expect(toggleOption(single, d, "sqlite").optionIds).toEqual(["sqlite"]);
    expect(toggleOption(single, d, "pg").optionIds).toEqual([]);
    const m = initialDrafts([multi], [])["t"];
    const m2 = toggleOption(multi, toggleOption(multi, m, "mac"), "linux");
    expect(m2.optionIds).toEqual(["mac", "linux"]);
    expect(toggleOption(multi, m2, "mac").optionIds).toEqual(["linux"]);
  });

  it("includes other text only when allowed and trims it", () => {
    const drafts = initialDrafts([multi, freeText], []);
    drafts.t = { ...drafts.t, otherText: "  BSD " };
    drafts.f = { ...drafts.f, otherText: "because" };
    expect(answerInputs([multi, freeText], drafts)).toEqual([
      { questionId: "t", optionIds: [], otherText: "BSD" },
      { questionId: "f", optionIds: [], otherText: "because" },
    ]);
  });

  it("offers Save progress only for partially answered multi-question items", () => {
    const drafts = initialDrafts([single, multi], []);
    expect(canSavePartial([single, multi], [], drafts)).toBe(true);
    expect(canSavePartial([single], [], initialDrafts([single], []))).toBe(false);
  });

  it("maps digits to the focused or first unanswered question", () => {
    const drafts = initialDrafts([single, multi], []);
    expect(activeQuestionId([single, multi], drafts, null)).toBe("t");
    expect(activeQuestionId([single, multi], drafts, "db")).toBe("db");
    const next = pickByNumber([single, multi], drafts, null, 2);
    expect(next.t.optionIds).toEqual(["linux"]);
    expect(pickByNumber([single, multi], drafts, null, 5)).toBe(drafts);
  });

  it("re-opens a saved answer for editing", () => {
    const d = draftFromAnswer(multi, { questionId: "t", optionIds: ["mac", "gone"], optionLabels: [], otherText: "x" });
    expect(d).toEqual({ optionIds: ["mac"], otherText: "x", otherOpen: true });
  });

  it("summarizes answers and maps approval answers to decisions", () => {
    expect(answerSummary({ questionId: "t", optionIds: ["mac"], optionLabels: ["macOS"], otherText: "BSD" })).toBe(
      "macOS, Other: BSD",
    );
    expect(answerSummary({ questionId: "f", optionIds: [], optionLabels: [], otherText: "because" })).toBe("because");
    expect(approvalDecisionFromAnswer([{ questionId: "decision", optionIds: ["deny"] }], " nope ")).toEqual({
      type: "Deny",
      value: "nope",
    });
    expect(approvalDecisionFromAnswer([{ questionId: "decision", optionIds: ["allow_session"] }])).toEqual({
      type: "AllowForSession",
    });
    expect(approvalDecisionFromAnswer([])).toBeNull();
  });

  it("turns 409 and network failures into user-facing messages", () => {
    expect(errorMessage(new ApiError(409, "conflict", "x"), "f")).toMatch(/already answered elsewhere/i);
    expect(errorMessage(new TypeError("Failed to fetch"), "f")).toMatch(/offline/i);
    expect(errorMessage(new ApiError(400, "bad", "Pick one option"), "f")).toBe("Pick one option");
  });
});
