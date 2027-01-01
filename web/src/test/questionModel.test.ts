import { describe, expect, it } from "vitest";
import { ApiError, type UserInboxItem, type UserInboxQuestion } from "../api";
import {
  activeQuestionId,
  answerInputs,
  answerSummary,
  approvalDecisionFromAnswer,
  canSavePartial,
  draftFromAnswer,
  enterOnChip,
  errorMessage,
  initialDrafts,
  instantMode,
  questionsSignature,
  withMissingDrafts,
  isComplete,
  pickByNumber,
  promptKind,
  reconciledDrafts,
  toggleOption,
  toggleOther,
  editOther,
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
    expect(answerInputs([single, multi], answers, next)).toEqual([{ questionId: "t", optionIds: ["mac"] }]);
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
    expect(answerInputs([multi, freeText], [], drafts)).toEqual([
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
    expect(d).toEqual({ optionIds: ["mac"], otherText: "x", otherOpen: true, touched: true });
  });

  it("marks edits as touched but not pre-selected defaults", () => {
    const fresh = initialDrafts([single, multi], []);
    expect(fresh.db.touched).toBe(false);
    expect(toggleOption(multi, fresh.t, "mac").touched).toBe(true);
    expect(toggleOther(fresh.t).touched).toBe(true);
    expect(editOther(fresh.t, "BSD").touched).toBe(true);
    expect(pickByNumber([single, multi], fresh, null, 1).t.touched).toBe(true);
    expect(draftFromAnswer(single, { questionId: "db", optionIds: ["pg"], optionLabels: ["Postgres"] }).touched).toBe(
      true,
    );
  });

  it("an untouched default gives way to an answer saved on another device", () => {
    // Built with q1 default `pg`; another device then saved q1 = `sqlite`.
    const drafts = initialDrafts([single, multi], []);
    expect(drafts.db.optionIds).toEqual(["pg"]);
    const elsewhere = [{ questionId: "db", optionIds: ["sqlite"], optionLabels: ["SQLite"] }];
    const reconciled = reconciledDrafts([single, multi], elsewhere, drafts);
    expect(reconciled.db).toBeUndefined();
    expect(reconciled.t).toBeDefined();
    const next = { ...reconciled, t: toggleOption(multi, reconciled.t, "mac") };
    expect(isComplete([single, multi], elsewhere, next)).toBe(true);
    expect(answerInputs([single, multi], elsewhere, next)).toEqual([{ questionId: "t", optionIds: ["mac"] }]);
    // Even unreconciled drafts never send an untouched default over a saved answer.
    expect(answerInputs([single], elsewhere, drafts)).toEqual([]);
  });

  it("an untouched default is still sent when nothing is saved", () => {
    const drafts = initialDrafts([single], []);
    expect(reconciledDrafts([single], [], drafts)).toBe(drafts);
    expect(answerInputs([single], [], drafts)).toEqual([{ questionId: "db", optionIds: ["pg"] }]);
    expect(answerInputs([single], undefined, drafts)).toEqual([{ questionId: "db", optionIds: ["pg"] }]);
  });

  it("a touched draft survives an answer saved elsewhere", () => {
    const drafts = initialDrafts([single], []);
    drafts.db = toggleOption(single, drafts.db, "sqlite");
    const elsewhere = [{ questionId: "db", optionIds: ["pg"], optionLabels: ["Postgres"] }];
    const reconciled = reconciledDrafts([single], elsewhere, drafts);
    expect(reconciled.db.optionIds).toEqual(["sqlite"]);
    expect(answerInputs([single], elsewhere, reconciled)).toEqual([{ questionId: "db", optionIds: ["sqlite"] }]);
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

  it("picks one-step modes only for approvals, legacy and a lone plain single-select ask_user", () => {
    expect(instantMode("approval", [single])).toBe("approval");
    expect(instantMode("legacy", [single])).toBe("legacy");
    expect(instantMode("askUser", [single])).toBe("single");
    expect(instantMode("askUser", [multi])).toBeNull();
    expect(instantMode("askUser", [freeText])).toBeNull();
    expect(instantMode("askUser", [single, single])).toBeNull();
    expect(instantMode("question", [single])).toBeNull();
  });

  it("Enter on a chip selects it first and only sends what is focused", () => {
    const drafts = initialDrafts([single, multi], []);
    // Unselected single-select chip: selected, but not sent while Targets is unanswered.
    let res = enterOnChip([single, multi], [], drafts, "db", "sqlite");
    expect(res.drafts.db.optionIds).toEqual(["sqlite"]);
    expect(res.submit).toBe(false);
    // Unselected multi chip: checked, never sent in the same keypress.
    res = enterOnChip([single, multi], [], res.drafts, "t", "mac");
    expect(res.drafts.t.optionIds).toEqual(["mac"]);
    expect(res.submit).toBe(false);
    // Complete now: Enter on the unselected Postgres chip switches to it and sends.
    res = enterOnChip([single, multi], [], res.drafts, "db", "pg");
    expect(res.drafts.db.optionIds).toEqual(["pg"]);
    expect(res.submit).toBe(true);
    // Enter on an already-selected chip sends as is.
    expect(enterOnChip([single, multi], [], res.drafts, "t", "mac").submit).toBe(true);
  });

  it("signature covers prompts and labels; missing questions get fresh drafts", () => {
    const reworded = { ...single, prompt: "Which DB?" };
    const relabeled = { ...single, options: [{ id: "pg", label: "PG" }, single.options[1]] };
    expect(questionsSignature([reworded])).not.toBe(questionsSignature([single]));
    expect(questionsSignature([relabeled])).not.toBe(questionsSignature([single]));
    expect(questionsSignature([{ ...single }])).toBe(questionsSignature([single]));

    const drafts = initialDrafts([single], []);
    const more = withMissingDrafts([single, multi], [], drafts);
    expect(more.t).toEqual({ optionIds: [], otherText: "", otherOpen: false, touched: false });
    // Saved answers don't get a draft; nothing missing returns the same object.
    const saved = [{ questionId: "t", optionIds: ["mac"], optionLabels: ["macOS"] }];
    expect(withMissingDrafts([single, multi], saved, drafts)).toBe(drafts);
  });

  it("turns 409 and network failures into user-facing messages", () => {
    expect(errorMessage(new ApiError(409, "conflict", "x"), "f")).toMatch(/already answered elsewhere/i);
    expect(errorMessage(new TypeError("Failed to fetch"), "f")).toMatch(/offline/i);
    expect(errorMessage(new ApiError(400, "bad", "Pick one option"), "f")).toBe("Pick one option");
  });
});
